package com.fallahibagaskara.museswitcher

import android.webkit.WebView
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import java.util.UUID
import kotlin.coroutines.coroutineContext

/**
 * Group-chat engine, ported from iOS GroupChatEngine.swift (itself the
 * desktop engine): one batch at a time, at most 3 turns in flight with the
 * rest visibly Queued, per-account lock, 800 ms start stagger, @Muse
 * auto-routing with sticky account / cooldown / one failover, Parallel /
 * Review / A2A, draft protection, no blind resend, logged-out accounts
 * reported per turn, partial replies kept on timeout/cancel.
 *
 * Android differences, deliberate: running WebViews stay attached behind
 * the thread UI at real size (a detached or GONE WebView gets throttled),
 * and a dead renderer fails only its own turn (WebViewManager handles
 * onRenderProcessGone; the poll then goes silent and times the turn out
 * cleanly). WebViews this batch created cold are discarded while a queue
 * still needs the memory, exactly as on iOS.
 */
class GroupEngine(
    private val store: AppStore,
    private val webViews: WebViewManager,
    private val scope: CoroutineScope,
    private val onUpdate: () -> Unit
) {
    companion object {
        const val MAX_CONCURRENT = 3
        private const val POLL_DEADLINE_MS = 300_000L
        private const val COOLDOWN_MS = 120_000L
        private const val STICKY_MAX_USED = 85
    }

    var isRunning = false; private set
    var runningGroupId: String? = null; private set
    /** WebViews the UI must keep attached, at real size, while listed. */
    val mountedWebViews = mutableListOf<WebView>()
    val progressByMessage = mutableMapOf<String, String>()
    var onMountChanged: (() -> Unit)? = null

    private var batchId: String? = null
    private var batchGroupId: String? = null
    private var batchJob: Job? = null
    private val batchMessageIds = mutableSetOf<String>()
    private val sentMessageIds = mutableSetOf<String>()
    private val sentAccountIds = mutableSetOf<String>()
    private val webViewsByAccount = mutableMapOf<String, WebView>()
    private val pageJobs = mutableMapOf<String, Pair<WebView, String>>()
    private val activeAccountIds = mutableSetOf<String>()
    private var nextStartAllowed = 0L

    private val stickyByGroup = mutableMapOf<String, String>()
    private val cooldownUntil = mutableMapOf<String, Long>()
    private val lastAssignedAt = mutableMapOf<String, Long>()
    private val knowledgeSynced = mutableMapOf<String, String>()

    private data class Member(
        val account: MuseAccount, val role: String?,
        val displayName: String = account.name
    )
    private data class JobSpec(val accountId: String, val messageId: String, val autoRouted: Boolean)
    private data class Success(val accountId: String, val name: String, val reply: String)
    private sealed class Outcome {
        data class Ok(val success: Success) : Outcome()
        object Failed : Outcome()
        object Cancelled : Outcome()
    }

    // ---- Public API ----

    /** Returns null when the round started, else a localized refusal. */
    fun send(groupId: String, text: String, chipTargetIds: List<String>, autoClaude: Boolean): String? {
        if (isRunning) return L("Another group chat round is still running. Wait for it to finish, or cancel it first.", "Ronde chat grup lain masih jalan. Tunggu selesai, atau batalkan dulu.", "另一个群聊轮次仍在运行。等它结束，或先取消它。")
        if (text.trim().isEmpty()) return L("The message is empty.", "Pesannya kosong.", "消息为空。")
        val group = store.group(groupId) ?: return L("This group no longer exists.", "Grup ini sudah tidak ada.", "此群组已不存在。")
        val eligible = eligibleMembers(group)
        if (eligible.isEmpty()) return L("This group has no members whose accounts still exist.", "Grup ini tidak punya anggota yang akunnya masih ada.", "此群组没有账号仍存在的成员。")

        val parsed = GroupLogic.parseMentions(text, eligible.map { it.account.id to it.account.name })
        val dispatch = mutableListOf<Pair<Member, Boolean>>()
        if (parsed.mentionAll) {
            eligible.forEach { dispatch.add(it to false) }
        } else {
            val explicitIds = if (parsed.memberIds.isNotEmpty()) parsed.memberIds else chipTargetIds
            for (id in explicitIds) {
                eligible.firstOrNull { it.account.id == id }?.let { hit ->
                    if (dispatch.none { it.first.account.id == id }) dispatch.add(hit to false)
                }
            }
            val wantsAuto = autoClaude || "muse" in parsed.channels
            if (wantsAuto && dispatch.isEmpty()) {
                val picked = pickAutoAccount(groupId, eligible, emptySet())
                    ?: return L("All Muse accounts in this group have exhausted their quota, based on the last quota reading, so @Muse has nobody to route to.", "Semua akun Muse di grup ini kuotanya habis, berdasarkan pembacaan kuota terakhir, jadi @Muse tidak punya tujuan rute.", "根据上次额度读取，此群组所有 Muse 账号额度已耗尽，所以 @Muse 无处可路由。")
                dispatch.add(picked to true)
            }
            if (dispatch.isEmpty()) eligible.forEach { dispatch.add(it to false) }
        }

        val now = System.currentTimeMillis()
        group.messages.add(GroupChatMessage(
            isUser = true, senderName = "Me", content = text, date = now,
            status = GroupChatStatus.DONE,
            targets = dispatch.map { it.first.account.id }.toMutableList()
        ))
        val jobs = mutableListOf<JobSpec>()
        val total = dispatch.size
        dispatch.forEachIndexed { index, item ->
            var stage: String? = null
            if (group.workflowMode == GroupWorkflowMode.REVIEW && total >= 2) {
                stage = when {
                    index == 0 -> L("Initial draft", "Draf awal", "初稿")
                    index == total - 1 && total >= 3 -> L("Final synthesis", "Sintesis akhir", "最终综合")
                    else -> L("Cross review", "Review silang", "交叉评审")
                }
            }
            val m = GroupChatMessage(
                accountId = item.first.account.id,
                senderName = item.first.account.name,
                colorHex = item.first.account.colorHex,
                date = now + index + 1,
                status = GroupChatStatus.QUEUED,
                stageLabel = stage, hopDepth = 0, autoRouted = item.second
            )
            group.messages.add(m)
            jobs.add(JobSpec(item.first.account.id, m.id, item.second))
        }
        store.saveGroups()
        val mode = group.workflowMode
        launch(groupId, jobs.map { it.messageId }.toSet()) { id ->
            when {
                mode == GroupWorkflowMode.REVIEW && jobs.size >= 2 ->
                    runReview(id, groupId, jobs, text)
                mode == GroupWorkflowMode.A2A_RELAY -> {
                    val visited = jobs.map { it.accountId }.toSet()
                    runConcurrently(jobs) { job -> runA2a(id, groupId, job, text, 0, visited) }
                }
                else -> runConcurrently(jobs) { job -> runJob(id, groupId, job, text, null, null) }
            }
        }
        return null
    }

    fun retry(groupId: String, messageId: String): String? {
        if (isRunning) return L("Another group chat round is still running. Wait for it to finish, or cancel it first.", "Ronde chat grup lain masih jalan. Tunggu selesai, atau batalkan dulu.", "另一个群聊轮次仍在运行。等它结束，或先取消它。")
        val group = store.group(groupId) ?: return L("That message no longer exists.", "Pesan itu sudah tidak ada.", "该消息已不存在。")
        if (group.isTeam) return retryTeam(groupId, messageId)
        val index = group.messages.indexOfFirst { it.id == messageId }
        if (index < 0) return L("That message no longer exists.", "Pesan itu sudah tidak ada.", "该消息已不存在。")
        val message = group.messages[index]
        if (message.isUser || message.status !in listOf(
                GroupChatStatus.FAILED, GroupChatStatus.NEEDS_LOGIN, GroupChatStatus.TIMED_OUT)
        ) return L("Only a failed reply can be retried.", "Hanya balasan yang gagal yang bisa dicoba lagi.", "只有失败的回复可以重试。")
        val account = store.account(message.accountId)
            ?: return L("That account no longer exists, so the reply cannot be retried.", "Akun itu sudah tidak ada, jadi balasannya tidak bisa dicoba lagi.", "该账号已不存在，所以无法重试回复。")
        val question = group.messages.subList(0, index).lastOrNull { it.isUser }?.content
        if (question.isNullOrBlank()) return L("The original question could not be found.", "Pertanyaan aslinya tidak ditemukan.", "找不到原始问题。")
        message.status = GroupChatStatus.QUEUED
        message.content = ""; message.error = null
        message.senderName = account.name; message.colorHex = account.colorHex
        store.saveGroups()
        val job = JobSpec(account.id, messageId, message.autoRouted)
        launch(groupId, setOf(messageId)) { id -> runJob(id, groupId, job, question, null, null) }
        return null
    }

    // ---- Team room (desktop send_team_message / run_team_queue) ----

    /**
     * One room message: @all wakes everyone, @mentions wake those
     * members, otherwise the orchestrator replies and can delegate by
     * mentioning teammates (queue, max 8 turns, 3 per member).
     */
    fun sendTeam(
        groupId: String, text: String, replyToId: String?,
        attachments: List<TeamAttachment>
    ): String? {
        if (isRunning) return L("Another round is still running. Wait for it to finish, or cancel it first.", "Ronde lain masih jalan. Tunggu selesai, atau batalkan dulu.", "另一个轮次仍在运行。等它结束，或先取消它。")
        if (text.trim().isEmpty() && attachments.isEmpty()) {
            return L("Write a message or attach a file first.", "Tulis pesan atau lampirkan file dulu.", "请先写消息或附加文件。")
        }
        val group = store.group(groupId) ?: return L("This team no longer exists.", "Tim ini sudah tidak ada.", "此团队已不存在。")
        val eligible = eligibleMembers(group)
        if (eligible.isEmpty()) return L("No team member is available right now.", "Tidak ada anggota tim yang tersedia saat ini.", "目前没有可用的团队成员。")
        val members = eligible.map { it.account.id to it.displayName }
        val targetIds = TeamLogic.routeTargets(text, members, group.orchestratorId)
        val now = System.currentTimeMillis()
        val trigger = GroupChatMessage(
            isUser = true, senderName = "You", content = text.trim(),
            date = now, status = GroupChatStatus.DONE,
            targets = targetIds.toMutableList(),
            replyToId = replyToId,
            mentions = targetIds.toMutableList(),
            attachments = attachments.toMutableList()
        )
        group.messages.add(trigger)
        val jobs = mutableListOf<JobSpec>()
        for (id in targetIds) {
            val member = eligible.first { it.account.id == id }
            val m = GroupChatMessage(
                accountId = id, senderName = member.displayName,
                colorHex = group.profileFor(id)?.colorHex ?: member.account.colorHex,
                date = now + jobs.size + 1, status = GroupChatStatus.QUEUED,
                hopDepth = 0, replyToId = trigger.id
            )
            group.messages.add(m)
            jobs.add(JobSpec(id, m.id, false))
        }
        store.saveGroups()
        launch(groupId, jobs.map { it.messageId }.toSet()) { batch ->
            runTeamQueue(batch, groupId, trigger.id, jobs, attachments)
        }
        return null
    }

    fun retryTeam(groupId: String, messageId: String): String? {
        if (isRunning) return L("Another round is still running. Wait for it to finish, or cancel it first.", "Ronde lain masih jalan. Tunggu selesai, atau batalkan dulu.", "另一个轮次仍在运行。等它结束，或先取消它。")
        val group = store.group(groupId) ?: return L("That message no longer exists.", "Pesan itu sudah tidak ada.", "该消息已不存在。")
        val message = group.messages.firstOrNull { it.id == messageId }
            ?: return L("That message no longer exists.", "Pesan itu sudah tidak ada.", "该消息已不存在。")
        if (message.isUser || message.status !in listOf(
                GroupChatStatus.FAILED, GroupChatStatus.NEEDS_LOGIN,
                GroupChatStatus.TIMED_OUT)
        ) return L("Only a failed reply can be retried.", "Hanya balasan yang gagal yang bisa dicoba lagi.", "只有失败的回复可以重试。")
        val accountId = message.accountId
            ?: return L("That reply has no sender.", "Balasan itu tidak punya pengirim.", "该回复没有发送者。")
        if (store.account(accountId) == null) {
            return L("That team member is not available.", "Anggota tim itu tidak tersedia.", "该团队成员不可用。")
        }
        val trigger = group.messages.firstOrNull { it.id == message.replyToId }
            ?: group.messages.lastOrNull { it.isUser }
            ?: return L("Original message not found.", "Pesan asli tidak ditemukan.", "找不到原始消息。")
        message.status = GroupChatStatus.QUEUED
        message.content = ""; message.error = null
        store.saveGroups()
        val job = JobSpec(accountId, messageId, false)
        launch(groupId, setOf(messageId)) { batch ->
            runTeamQueue(batch, groupId, trigger.id, listOf(job), trigger.attachments)
        }
        return null
    }

    private suspend fun runTeamQueue(
        id: String, groupId: String, triggerId: String,
        initialJobs: List<JobSpec>, attachments: List<TeamAttachment>
    ) {
        val queue = ArrayDeque(initialJobs.map { it to 0 })
        // Budget per user-triggered chain; progress refills it,
        // repeats and a hard ceiling stop loops (mirrors the Tauri
        // TeamTurnBudget). A new user message resets it.
        val memberCount = store.group(groupId)?.members?.size ?: queue.size
        var budgetRemaining = (maxOf(1, memberCount) * 6).coerceIn(18, 36)
        var turns = 0
        val turnsByMember = mutableMapOf<String, Int>()
        val lastReplyByMember = mutableMapOf<String, String>()
        while (queue.isNotEmpty()) {
            if (!alive(id)) return
            val (job, hopDepth) = queue.removeFirst()
            if (turns >= 64 || budgetRemaining == 0) {
                updateMessage(id, groupId, job.messageId, true) {
                    it.status = GroupChatStatus.FAILED
                    it.error = L("Team turn limit reached for this message ($turns turns used). Send a new message to continue the chain.", "Batas giliran tim tercapai untuk pesan ini ($turns giliran terpakai). Kirim pesan baru untuk melanjutkan rantai.", "此消息已达团队轮次上限（已用 $turns 轮）。发送新消息以继续。")
                }
                continue
            }
            val memberTurns = (turnsByMember[job.accountId] ?: 0) + 1
            if (memberTurns > 16) {
                updateMessage(id, groupId, job.messageId, true) {
                    it.status = GroupChatStatus.FAILED
                    it.error = L("This teammate already took 16 turns for this message. Send a new message to continue.", "Rekan tim ini sudah mengambil 16 giliran untuk pesan ini. Kirim pesan baru untuk melanjutkan.", "这位队友已为此消息轮了 16 次。发送新消息以继续。")
                }
                continue
            }
            turnsByMember[job.accountId] = memberTurns
            turns++
            budgetRemaining--

            val group = store.group(groupId) ?: return
            val eligible = eligibleMembers(group)
            val member = eligible.firstOrNull { it.account.id == job.accountId }
            if (member == null) {
                updateMessage(id, groupId, job.messageId, true) {
                    it.status = GroupChatStatus.FAILED
                    it.error = L("That team member is not available.", "Anggota tim itu tidak tersedia.", "该团队成员不可用。")
                }
                continue
            }
            val members = eligible.map { it.account.id to it.displayName }
            val prompt = TeamLogic.buildTeamPrompt(
                group, job.accountId, members, triggerId) +
                "\n[turn:${newId().take(8)}]"
            val outcome = runSingleTurn(
                id, groupId, job.accountId, job.messageId, prompt, null, hopDepth,
                promptOverride = prompt,
                attachments = if (hopDepth == 0) attachments else emptyList()
            )
            val success = (outcome as? Outcome.Ok)?.success ?: continue
            if (!alive(id)) return

            val parsed = TeamLogic.parseTeamReply(success.reply)
            val visible = parsed.visible.ifEmpty { "Done." }
            val normalizedReply = visible.split(Regex("\\s+")).filter { it.isNotEmpty() }
                .joinToString(" ").lowercase()
            val freshReply = normalizedReply.isEmpty() ||
                lastReplyByMember[job.accountId] != normalizedReply
            if (freshReply) {
                lastReplyByMember[job.accountId] = normalizedReply
                if (turns + budgetRemaining < 64) budgetRemaining++
            }
            val mentionedIds = mutableListOf<String>()
            store.group(groupId)?.let { team ->
                val now = System.currentTimeMillis()
                team.messages.firstOrNull { it.id == job.messageId }?.let {
                    it.content = visible
                    it.status = GroupChatStatus.DONE
                    it.error = null
                }
                TeamLogic.applyTeamActions(
                    team, members, job.accountId, member.displayName,
                    parsed.actions, now)
                TeamLogic.applyTeamReactions(
                    team, job.accountId, member.displayName, parsed.reactions, now)
                val mentions = TeamLogic.parseTeamMentions(visible, members)
                val next = if (mentions.mentionAll) {
                    members.map { it.first }.filter { it != job.accountId }
                } else {
                    mentions.memberIds.filter { it != job.accountId }
                }
                mentionedIds.addAll(next)
                team.messages.firstOrNull { it.id == job.messageId }?.let {
                    it.mentions = next.toMutableList()
                }
                store.saveGroups()
                onUpdate()
            }
            if (!freshReply) continue
            for (nextId in mentionedIds) {
                if (!alive(id)) return
                val nextMember = eligible.firstOrNull { it.account.id == nextId }
                    ?: continue
                val m = GroupChatMessage(
                    accountId = nextId, senderName = nextMember.displayName,
                    colorHex = store.group(groupId)?.profileFor(nextId)?.colorHex
                        ?: nextMember.account.colorHex,
                    status = GroupChatStatus.QUEUED, hopDepth = hopDepth + 1,
                    replyToId = job.messageId
                )
                batchMessageIds.add(m.id)
                store.group(groupId)?.messages?.add(m)
                store.saveGroups(); onUpdate()
                queue.addLast(JobSpec(nextId, m.id, false) to hopDepth + 1)
            }
        }
    }

    fun cancel() {
        val groupId = batchGroupId ?: return
        batchId = null // invalidate first: stragglers write nowhere
        batchJob?.cancel()
        val owned = batchMessageIds.toSet()
        val sent = sentMessageIds.toSet()
        store.group(groupId)?.let { group ->
            for (m in group.messages) {
                if (m.id in owned && !m.status.isTerminal) {
                    val wasSending = m.status == GroupChatStatus.SENDING
                    m.status = GroupChatStatus.CANCELLED
                    m.error = when {
                        m.id in sent -> L("Stopped watching. The prompt was already sent, so Muse may still answer in that chat.", "Berhenti memantau. Prompt sudah terkirim, jadi Muse mungkin tetap menjawab di chat itu.", "已停止监控。提示词已经发送，所以 Muse 可能仍会在该聊天中回复。")
                        wasSending -> L("Cancelled while sending, so the prompt may or may not have been delivered. Open the account to check the chat.", "Dibatalkan saat mengirim, jadi prompt mungkin terkirim atau tidak. Buka akunnya untuk memeriksa chat.", "在发送时取消，所以提示词可能已送达也可能没有。打开账号查看聊天。")
                        else -> L("Cancelled before this prompt was sent.", "Dibatalkan sebelum prompt ini terkirim.", "在此提示词发送前已取消。")
                    }
                }
            }
            store.saveGroups()
        }
        cleanupPageJobs()
        teardown(groupId)
    }

    fun invalidateKnowledge(groupId: String) {
        knowledgeSynced.keys.removeAll { it.startsWith("$groupId|") }
    }

    // ---- Batch lifecycle ----

    private fun launch(groupId: String, messageIds: Set<String>, work: suspend (String) -> Unit) {
        val id = newId()
        batchId = id; batchGroupId = groupId
        batchMessageIds.clear(); batchMessageIds.addAll(messageIds)
        sentMessageIds.clear(); sentAccountIds.clear(); webViewsByAccount.clear()
        pageJobs.clear(); activeAccountIds.clear(); mountedWebViews.clear()
        progressByMessage.clear(); nextStartAllowed = 0L
        isRunning = true; runningGroupId = groupId
        onUpdate()
        batchJob = scope.launch {
            try { work(id) } catch (e: Exception) { /* cancellation lands here */ }
            if (batchId == id) { batchId = null; teardown(groupId) }
        }
    }

    private fun teardown(groupId: String) {
        for (accountId in sentAccountIds) {
            val view = webViewsByAccount[accountId] ?: continue
            // Only when the app-wide route is still this account's:
            // fetching quota through another member's proxy would
            // leak this account's traffic onto the wrong exit IP.
            if (store.account(accountId) != null && webViews.existing(accountId) === view &&
                webViews.proxyRouteReady(accountId)
            ) {
                webViews.quota.refresh(accountId, view, force = true)
            }
        }
        batchJob = null; batchGroupId = null
        batchMessageIds.clear(); sentMessageIds.clear(); sentAccountIds.clear()
        webViewsByAccount.clear(); pageJobs.clear(); activeAccountIds.clear()
        mountedWebViews.clear(); progressByMessage.clear()
        isRunning = false; runningGroupId = null
        onMountChanged?.invoke(); onUpdate()
    }

    private fun cleanupPageJobs() {
        for ((view, jobId) in pageJobs.values) {
            try {
                view.evaluateJavascript(
                    "(() => { try { const j = window.__museGroupJobs && window.__museGroupJobs['$jobId']; " +
                        "if (j && j.observer) j.observer.disconnect(); " +
                        "if (window.__museGroupJobs) delete window.__museGroupJobs['$jobId']; } catch (_) {} })();",
                    null
                )
            } catch (e: Exception) { }
        }
    }

    private suspend fun runConcurrently(jobs: List<JobSpec>, work: suspend (JobSpec) -> Unit) =
        coroutineScope { jobs.map { async { work(it) } }.awaitAll() }

    private fun isCurrent(id: String) = batchId == id

    private suspend fun alive(id: String) = isCurrent(id) && coroutineContext.isActive

    /**
     * Permit = a free wave slot AND the account free AND the proxy
     * route compatible. Android's ProxyController is process-wide
     * (see WebViewManager), so turns running at the same time must
     * share one effective route: same proxy, or all direct. A turn
     * whose account's proxy differs from every active turn's waits
     * (visibly Queued) until the wave drains, then the route is
     * switched for it alone — serialised, never leaked through
     * another account's proxy. Polling on the main dispatcher keeps
     * this single-threaded and race-free; 150 ms is far below any
     * turn's timescale.
     */
    private suspend fun acquirePermit(id: String, accountId: String): Boolean {
        while (true) {
            if (!alive(id)) return false
            val account = store.account(accountId)
            val myKey = account?.let { webViews.effectiveProxyKey(it) } ?: "direct"
            val routeCompatible = activeAccountIds.all { activeId ->
                val active = store.account(activeId)
                (active?.let { webViews.effectiveProxyKey(it) } ?: "direct") == myKey
            }
            if (activeAccountIds.size < MAX_CONCURRENT &&
                accountId !in activeAccountIds && routeCompatible
            ) {
                activeAccountIds.add(accountId); return true
            }
            delay(150)
        }
    }

    private suspend fun waitForStartSlot(id: String): Boolean {
        val now = System.currentTimeMillis()
        val startAt = maxOf(now, nextStartAllowed)
        nextStartAllowed = startAt + 800
        if (startAt > now) delay(startAt - now)
        return alive(id)
    }

    // ---- Modes ----

    private suspend fun runReview(id: String, groupId: String, jobs: List<JobSpec>, rawText: String) {
        val draft = when (val o = runJob(id, groupId, jobs[0], rawText, GroupLogic.reviewDraftInstruction(), null)) {
            is Outcome.Ok -> o.success
            Outcome.Cancelled -> return
            Outcome.Failed -> {
                for (rest in jobs.drop(1)) updateMessage(id, groupId, rest.messageId, true) {
                    it.status = GroupChatStatus.FAILED; it.error = L("Draft failed, review skipped", "Draf gagal, review dilewati", "草稿失败，已跳过评审")
                }
                return
            }
        }
        val hasSynthesis = jobs.size >= 3
        val critiqueJobs = if (hasSynthesis) jobs.subList(1, jobs.size - 1) else jobs.drop(1)
        val instruction = GroupLogic.reviewCritiqueInstruction(draft.name, draft.reply)
        val critiques = mutableListOf<Pair<String, String>>()
        for (job in critiqueJobs) {
            if (!alive(id)) return
            (runJob(id, groupId, job, rawText, instruction, null) as? Outcome.Ok)?.let {
                critiques.add(it.success.name to it.success.reply)
            }
        }
        if (hasSynthesis && alive(id)) {
            runJob(id, groupId, jobs.last(), rawText,
                GroupLogic.reviewSynthesisInstruction(draft.name, draft.reply, critiques), null)
        }
    }

    private suspend fun runA2a(
        id: String, groupId: String, job: JobSpec, rawText: String,
        hopDepth: Int, visitedIn: Set<String>
    ) {
        val success = (runJob(id, groupId, job, rawText, null, hopDepth) as? Outcome.Ok)?.success ?: return
        if (!alive(id)) return
        val group = store.group(groupId) ?: return
        if (hopDepth >= group.maxRelayHops) return
        val eligible = eligibleMembers(group)
        val parsed = GroupLogic.parseMentions(success.reply, eligible.map { it.account.id to it.account.name })
        val visited = visitedIn + success.accountId
        val nextIds = parsed.memberIds.filter { it !in visited }.take(2)
        for (nextId in nextIds) {
            if (!alive(id)) return
            val member = eligible.firstOrNull { it.account.id == nextId } ?: continue
            val m = GroupChatMessage(
                accountId = nextId, senderName = member.account.name,
                colorHex = member.account.colorHex, status = GroupChatStatus.QUEUED,
                stageLabel = "A2A Handoff #${hopDepth + 1}", hopDepth = hopDepth + 1
            )
            batchMessageIds.add(m.id)
            store.group(groupId)?.messages?.add(m); store.saveGroups(); onUpdate()
            val handoff = "Previous member \"${success.name}\" is handing off to you:\n---\n" +
                success.reply.take(3200) + "\n---\nOriginal question: $rawText"
            runA2a(id, groupId, JobSpec(nextId, m.id, false), handoff, hopDepth + 1, visited + nextId)
        }
    }

    /** One job with desktop failover: auto-routed jobs get exactly one retry elsewhere. */
    private suspend fun runJob(
        id: String, groupId: String, job: JobSpec, rawText: String,
        stageInstruction: String?, a2aHop: Int?
    ): Outcome {
        when (val first = runSingleTurn(id, groupId, job.accountId, job.messageId, rawText, stageInstruction, a2aHop)) {
            is Outcome.Ok -> { recordSuccess(first.success.accountId, groupId); return first }
            Outcome.Cancelled -> return Outcome.Cancelled
            Outcome.Failed -> cooldownUntil[job.accountId] = System.currentTimeMillis() + COOLDOWN_MS
        }
        if (!job.autoRouted || !alive(id)) return Outcome.Failed
        val group = store.group(groupId) ?: return Outcome.Failed
        val replacement = pickAutoAccount(groupId, eligibleMembers(group), setOf(job.accountId))
            ?: return Outcome.Failed
        progressByMessage.remove(job.messageId)
        updateMessage(id, groupId, job.messageId, true) {
            it.accountId = replacement.account.id
            it.senderName = replacement.account.name
            it.colorHex = replacement.account.colorHex
            it.autoRouted = true; it.status = GroupChatStatus.QUEUED
            it.content = ""; it.error = null
        }
        val second = runSingleTurn(id, groupId, replacement.account.id, job.messageId, rawText, stageInstruction, a2aHop)
        when (second) {
            is Outcome.Ok -> recordSuccess(second.success.accountId, groupId)
            Outcome.Failed -> cooldownUntil[replacement.account.id] = System.currentTimeMillis() + COOLDOWN_MS
            Outcome.Cancelled -> { }
        }
        return second
    }

    private fun recordSuccess(accountId: String, groupId: String) {
        stickyByGroup[groupId] = accountId
        cooldownUntil.remove(accountId)
    }

    // ---- @Muse auto-routing (iOS evaluateQuota / pickAutoAccount) ----

    private data class QuotaEval(val depleted: Boolean, val stickyOk: Boolean, val tier: Int, val used: Int)

    private fun evaluateQuota(accountId: String): QuotaEval {
        fun depleted(s: String?): Boolean {
            val v = (s ?: "").lowercase()
            return v.contains("已用尽") || v.contains("耗尽") || v.contains("depleted") ||
                v == "0%" || v == "已使用 100%"
        }
        fun low(s: String?): Boolean {
            val v = (s ?: "").lowercase(); return v.contains("偏低") || v.contains("low")
        }
        fun unlimited(s: String?): Boolean {
            val v = (s ?: "").lowercase(); return v.contains("无限") || v.contains("unlimited")
        }
        val d = store.quota[accountId] ?: return QuotaEval(false, true, 3, 50)
        if (unlimited(d.planValue)) return QuotaEval(false, true, 0, 0)
        val planDepleted = (d.planUsedPercent ?: -1) >= 100 || depleted(d.planValue)
        val planLow = !planDepleted && ((d.planUsedPercent ?: -1) >= STICKY_MAX_USED || low(d.planValue))
        val hasExtra = d.extraLabel != null || d.extraValue != null || d.extraUsedPercent != null
        val extraDepleted = hasExtra && ((d.extraUsedPercent ?: -1) >= 100 || depleted(d.extraValue))
        val extraLow = hasExtra && !extraDepleted &&
            ((d.extraUsedPercent ?: -1) >= STICKY_MAX_USED || low(d.extraValue))
        if (planDepleted) {
            return if (hasExtra && !extraDepleted) {
                QuotaEval(false, !extraLow, if (extraLow) 4 else 2,
                    d.extraUsedPercent ?: if (extraLow) 90 else 35)
            } else QuotaEval(true, false, 9, 100)
        }
        return QuotaEval(false, !planLow, if (planLow) 4 else 1,
            d.planUsedPercent ?: if (planLow) 90 else 40)
    }

    private fun pickAutoAccount(groupId: String, eligible: List<Member>, excluded: Set<String>): Member? {
        data class Candidate(
            val member: Member, val index: Int, val cooling: Boolean,
            val busy: Boolean, val eval: QuotaEval, val lastAssigned: Long
        )
        val now = System.currentTimeMillis()
        val usable = mutableListOf<Candidate>()
        eligible.forEachIndexed { index, member ->
            if (member.account.id in excluded) return@forEachIndexed
            val eval = evaluateQuota(member.account.id)
            if (eval.depleted) return@forEachIndexed
            usable.add(Candidate(
                member, index,
                (cooldownUntil[member.account.id] ?: 0L) > now,
                member.account.id in activeAccountIds,
                eval, lastAssignedAt[member.account.id] ?: 0L
            ))
        }
        if (usable.isEmpty()) return null
        val sticky = stickyByGroup[groupId]
        val picked = usable.firstOrNull {
            it.member.account.id == sticky && !it.busy && !it.cooling && it.eval.stickyOk
        }?.member ?: usable.sortedWith(
            compareBy({ it.cooling }, { it.busy }, { it.eval.tier },
                { it.eval.used }, { it.lastAssigned }, { it.index })
        )[0].member
        lastAssignedAt[picked.account.id] = now
        return picked
    }

    // ---- One turn ----

    private suspend fun runSingleTurn(
        id: String, groupId: String, accountId: String, messageId: String,
        rawText: String, stageInstruction: String?, a2aHop: Int?,
        promptOverride: String? = null,
        attachments: List<TeamAttachment> = emptyList()
    ): Outcome {
        if (!acquirePermit(id, accountId)) return Outcome.Cancelled
        updateMessage(id, groupId, messageId, true) {
            it.status = GroupChatStatus.PREPARING; it.error = null
        }
        var view: WebView? = null
        var wasCold = false
        val outcome = try {
            performTurn(id, groupId, accountId, messageId, rawText, stageInstruction, a2aHop, promptOverride, attachments) { v, cold ->
                view = v; wasCold = cold
            }
        } finally {
            if (isCurrent(id)) {
                progressByMessage.remove(messageId)
                view?.let { v ->
                    mountedWebViews.removeAll { it === v }
                    onMountChanged?.invoke()
                    if (wasCold && queueRemains(groupId, messageId) &&
                        webViews.existing(accountId) === v
                    ) webViews.discard(accountId)
                }
            }
            activeAccountIds.remove(accountId)
        }
        return outcome
    }

    private fun queueRemains(groupId: String, excluding: String): Boolean {
        val group = store.group(groupId) ?: return false
        return group.messages.any {
            it.id != excluding && it.id in batchMessageIds && it.status == GroupChatStatus.QUEUED
        }
    }

    private sealed class SendOutcome {
        object Sent : SendOutcome()
        object Cancelled : SendOutcome()
        data class NoComposer(val message: String) : SendOutcome()
        data class NeedsLogin(val message: String) : SendOutcome()
        data class Failed(val message: String) : SendOutcome()
    }

    private suspend fun performTurn(
        id: String, groupId: String, accountId: String, messageId: String,
        rawText: String, stageInstruction: String?, a2aHop: Int?,
        promptOverride: String? = null,
        attachments: List<TeamAttachment> = emptyList(),
        onView: (WebView, Boolean) -> Unit
    ): Outcome {
        fun fail(status: GroupChatStatus, message: String): Outcome {
            updateMessage(id, groupId, messageId, true) { it.status = status; it.error = message }
            return Outcome.Failed
        }
        if (!waitForStartSlot(id)) return Outcome.Cancelled
        val account = store.account(accountId)
            ?: return fail(GroupChatStatus.FAILED, L("This account was deleted before the prompt could be sent.", "Akun ini dihapus sebelum prompt bisa terkirim.", "此账号在提示词发送前已被删除。"))
        // Apply this account's proxy (process-wide on Android) and
        // wait for it before the page is touched. The permit already
        // guaranteed no turn with a different route is active.
        if (!webViews.prepareProxyFor(account)) {
            return fail(GroupChatStatus.FAILED,
                L("This account's proxy could not be applied on this device, so nothing was sent. Check its proxy settings, or turn the proxy off for this account.", "Proxy akun ini tidak bisa diterapkan di perangkat ini, jadi tidak ada yang terkirim. Periksa pengaturan proxy-nya, atau matikan proxy untuk akun ini.", "此账号的代理无法在本设备上应用，所以什么都没发送。请检查其代理设置，或为此账号关闭代理。"))
        }
        val group = store.group(groupId) ?: return Outcome.Failed

        val eligible = eligibleMembers(group)
        val role = group.members.firstOrNull { it.accountId == accountId }?.role
        val fingerprint = group.sharedContext + "|" +
            group.skills.filter { it.enabled }.joinToString(",") { it.name } + "|" + (role ?: "")
        val syncKey = "$groupId|$accountId"
        var a2aInstruction: String? = null
        if (a2aHop != null && group.workflowMode == GroupWorkflowMode.A2A_RELAY &&
            a2aHop < group.maxRelayHops
        ) {
            val peers = eligible.filter { it.account.id != accountId }.map { it.account.name }
            if (peers.isNotEmpty()) {
                a2aInstruction = GroupLogic.a2aRules(account.name, peers, group.maxRelayHops - a2aHop)
            }
        }
        val prompt = promptOverride ?: GroupLogic.buildPrompt(
            question = GroupLogic.stripRoutingMentions(rawText, eligible.map { it.account.name }),
            role = role, sharedContext = group.sharedContext, skills = group.skills,
            includeKnowledge = knowledgeSynced[syncKey] != fingerprint,
            stageInstruction = stageInstruction, a2aInstruction = a2aInstruction
        )

        val wasCold = webViews.existing(accountId) == null
        val view = webViews.webView(account)
        onView(view, wasCold)
        webViewsByAccount[accountId] = view
        if (mountedWebViews.none { it === view }) {
            mountedWebViews.add(view); onMountChanged?.invoke()
        }
        delay(300) // let the UI attach it; send-script visibility is geometry
        if (!alive(id)) return Outcome.Cancelled

        if (!waitForPage(id, view)) {
            if (!alive(id)) return Outcome.Cancelled
            return fail(GroupChatStatus.FAILED,
                L("muse.ai did not finish loading for this account. Check the connection, open the account once, then try again.", "muse.ai tidak selesai dimuat untuk akun ini. Periksa koneksi, buka akunnya sekali, lalu coba lagi.", "此账号的 muse.ai 未加载完成。请检查网络，打开一次账号，然后重试。"))
        }
        installHooksAndWake(view)
        if (composerHasDraft(view)) {
            if (!alive(id)) return Outcome.Cancelled
            return fail(GroupChatStatus.FAILED,
                L("This account has an unsent draft in its chat box, so nothing was sent — sending would have replaced it. Open the account, send or clear the draft, then try again.", "Akun ini punya draf belum terkirim di kotak chat-nya, jadi tidak ada yang terkirim — mengirim akan menggantikannya. Buka akunnya, kirim atau hapus drafnya, lalu coba lagi.", "此账号的聊天框里有未发送的草稿，所以什么都没发送——发送会替换它。打开账号，发送或清除草稿，然后重试。"))
        }
        if (!alive(id)) return Outcome.Cancelled

        if (attachments.isNotEmpty()) {
            val attachError = attachFiles(groupId, view, attachments)
            if (attachError != null) {
                return fail(GroupChatStatus.FAILED, attachError)
            }
            delay(900)
            if (!alive(id)) return Outcome.Cancelled
        }
        updateMessage(id, groupId, messageId, true) { it.status = GroupChatStatus.SENDING }
        val jobId = "job_" + UUID.randomUUID().toString().take(8)
        pageJobs[jobId] = view to jobId
        val sendJs = webViews.scripts.groupSend(jobId, prompt)

        var outcome = attemptSend(id, view, sendJs, jobId, 10)
        if (outcome is SendOutcome.NoComposer && alive(id)) {
            val path = android.net.Uri.parse(view.url ?: "").path ?: ""
            if (path != "/" && path.isNotEmpty()) {
                updateMessage(id, groupId, messageId, true) { it.status = GroupChatStatus.PREPARING }
                progressByMessage[messageId] = L("No chat box on that page — opening muse.ai home…", "Tidak ada kotak chat di halaman itu — membuka beranda muse.ai…", "该页面没有聊天框——正在打开 muse.ai 首页…")
                onUpdate()
                view.loadUrl(WebViewManager.MUSE_URL)
                waitForPage(id, view)
                if (!alive(id)) return Outcome.Cancelled
                installHooksAndWake(view)
                if (composerHasDraft(view)) {
                    progressByMessage.remove(messageId)
                    return fail(GroupChatStatus.FAILED,
                        L("This account has an unsent draft in its chat box, so nothing was sent — sending would have replaced it. Open the account, send or clear the draft, then try again.", "Akun ini punya draf belum terkirim di kotak chat-nya, jadi tidak ada yang terkirim — mengirim akan menggantikannya. Buka akunnya, kirim atau hapus drafnya, lalu coba lagi.", "此账号的聊天框里有未发送的草稿，所以什么都没发送——发送会替换它。打开账号，发送或清除草稿，然后重试。"))
                }
                progressByMessage.remove(messageId)
                if (attachments.isNotEmpty()) {
                    val attachError = attachFiles(groupId, view, attachments)
                    if (attachError != null) {
                        return fail(GroupChatStatus.FAILED, attachError)
                    }
                    delay(900)
                    if (!alive(id)) return Outcome.Cancelled
                }
                updateMessage(id, groupId, messageId, true) { it.status = GroupChatStatus.SENDING }
            }
            outcome = attemptSend(id, view, sendJs, jobId, 24)
        }

        if (!alive(id)) {
            if (outcome is SendOutcome.Sent) knowledgeSynced[syncKey] = fingerprint
            return Outcome.Cancelled
        }
        when (outcome) {
            SendOutcome.Cancelled -> return Outcome.Cancelled
            is SendOutcome.NeedsLogin -> return fail(GroupChatStatus.NEEDS_LOGIN, outcome.message)
            is SendOutcome.Failed -> return fail(GroupChatStatus.FAILED, outcome.message)
            is SendOutcome.NoComposer -> return fail(GroupChatStatus.FAILED, outcome.message)
            SendOutcome.Sent -> { }
        }
        knowledgeSynced[syncKey] = fingerprint
        sentMessageIds.add(messageId); sentAccountIds.add(accountId)
        progressByMessage.remove(messageId)
        updateMessage(id, groupId, messageId, true) {
            it.status = GroupChatStatus.WAITING; it.error = null
        }
        return poll(id, groupId, accountId, account.name, messageId, view, jobId)
    }

    /** Desktop build_attach_files_js: file input, else paste, else drop. */
    private suspend fun attachFiles(
        groupId: String, view: WebView, attachments: List<TeamAttachment>
    ): String? {
        val payload = org.json.JSONArray()
        for (attachment in attachments) {
            val file = store.attachmentFile(groupId, attachment)
            if (!file.exists()) {
                return L("Attachment could not be read: ${attachment.name}", "Lampiran tidak bisa dibaca: ${attachment.name}", "无法读取附件：${attachment.name}")
            }
            val bytes = try { file.readBytes() } catch (e: Exception) {
                return L("Attachment could not be read: ${attachment.name}", "Lampiran tidak bisa dibaca: ${attachment.name}", "无法读取附件：${attachment.name}")
            }
            payload.put(org.json.JSONObject()
                .put("name", attachment.name)
                .put("mimeType", attachment.mimeType)
                .put("dataBase64", android.util.Base64.encodeToString(
                    bytes, android.util.Base64.NO_WRAP)))
        }
        val result = view.evalJson(webViews.scripts.attachFiles(payload.toString()))
        return if (result?.optBoolean("ok") == true) null
        else localizeScriptError(
            result?.optString("error")?.trim()?.ifEmpty { null }
                ?: "The Muse composer did not accept the attachments")
    }

    private suspend fun attemptSend(
        id: String, view: WebView, sendJs: String, jobId: String, attempts: Int
    ): SendOutcome {
        var lastNoComposer = L(
            "No chat input found on the current page. Please switch to that account's page to check its sign-in status.",
            "Input chat tidak ditemukan di halaman saat ini. Pindah ke halaman akun itu untuk memeriksa status masuknya.",
            "当前页面找不到聊天输入框。请切换到该账号页面检查登录状态。")
        for (attempt in 0 until attempts) {
            if (!alive(id)) return SendOutcome.Cancelled
            val result = view.evalJson(sendJs)
            if (result != null) {
                if (result.optBoolean("ok")) return SendOutcome.Sent
                val status = result.optString("status").ifEmpty { "error" }
                val message = localizeScriptError(
                    result.optString("error").trim().ifEmpty { "Send failed." })
                when (status) {
                    "no_composer", "retry_soon" -> lastNoComposer = message
                    "needs_auth", "logged_out" -> return SendOutcome.NeedsLogin(message)
                    else -> return SendOutcome.Failed(message)
                }
            } else if (pageHasJob(view, jobId)) {
                // Result lost but the in-page job exists: may already have
                // sent. Retrying could deliver the prompt twice.
                return SendOutcome.Sent
            }
            if (attempt < attempts - 1) delay(500)
        }
        return SendOutcome.NoComposer(lastNoComposer)
    }

    private suspend fun poll(
        id: String, groupId: String, accountId: String, accountName: String,
        messageId: String, view: WebView, jobId: String
    ): Outcome {
        val pollJs = webViews.scripts.groupPoll(jobId, accountName)
        val deadline = System.currentTimeMillis() + POLL_DEADLINE_MS
        var silent = 0
        var lastRealText = ""
        while (System.currentTimeMillis() < deadline) {
            delay(700)
            if (!alive(id)) return Outcome.Cancelled
            val result = view.evalJson(pollJs)
            if (result == null) {
                if (!alive(id)) return Outcome.Cancelled
                silent++
                if (silent >= 25) {
                    updateMessage(id, groupId, messageId, true) {
                        it.status = GroupChatStatus.FAILED
                        it.error = L("This account's page stopped responding (Android may have reclaimed its renderer for memory). The prompt was sent — open the account to see the chat itself.", "Halaman akun ini berhenti merespons (Android mungkin mengambil alih renderer-nya demi memori). Prompt sudah terkirim — buka akunnya untuk melihat chat-nya sendiri.", "此账号页面停止响应（Android 可能为内存回收了其渲染器）。提示词已发送——打开账号查看聊天本身。")
                    }
                    return Outcome.Failed
                }
                continue
            }
            if (!alive(id)) return Outcome.Cancelled
            silent = 0
            val markdown = result.optString("markdown").trim()
            val text = markdown.ifEmpty { result.optString("text").trim() }
            when (result.optString("state").ifEmpty { "streaming" }) {
                "streaming" -> {
                    if (result.optBoolean("transient")) {
                        if (lastRealText.isEmpty() && text.isNotEmpty() &&
                            progressByMessage[messageId] != text
                        ) { progressByMessage[messageId] = text; onUpdate() }
                    } else if (text.isNotEmpty() && text != lastRealText) {
                        lastRealText = text
                        progressByMessage.remove(messageId)
                        updateMessage(id, groupId, messageId, false) { it.content = text }
                    }
                }
                "done" -> {
                    val reply = text.ifEmpty { lastRealText }
                    updateMessage(id, groupId, messageId, true) {
                        if (reply.isNotEmpty()) it.content = reply
                        it.status = GroupChatStatus.DONE; it.error = null
                    }
                    return Outcome.Ok(Success(accountId, accountName, reply))
                }
                "stalled_retry" -> {
                    // Desktop reloads and resends; we will not risk a duplicate.
                    updateMessage(id, groupId, messageId, true) {
                        it.status = GroupChatStatus.FAILED
                        it.error = L("The message looks stuck in \"sending\" on this account. It was not resent automatically, to avoid sending it twice — open the account to check the chat.", "Pesan terlihat macet di \"mengirim\" di akun ini. Tidak dikirim ulang otomatis, supaya tidak terkirim dua kali — buka akunnya untuk memeriksa chat.", "消息在此账号上似乎卡在\"发送中\"。为避免重复发送，没有自动重发——打开账号查看聊天。")
                    }
                    return Outcome.Failed
                }
                "needs_auth" -> {
                    updateMessage(id, groupId, messageId, true) {
                        it.status = GroupChatStatus.NEEDS_LOGIN
                        it.error = localizeScriptError(result.optString("error").trim()
                            .ifEmpty { "This account needs attention on its own page." })
                    }
                    return Outcome.Failed
                }
                else -> {
                    val rawMessage = result.optString("error").trim().ifEmpty { "Reply error." }
                    val message = localizeScriptError(rawMessage)
                    updateMessage(id, groupId, messageId, true) {
                        it.status = if (isTimeoutMessage(rawMessage)) GroupChatStatus.TIMED_OUT
                        else GroupChatStatus.FAILED
                        it.error = message
                    }
                    return Outcome.Failed
                }
            }
        }
        updateMessage(id, groupId, messageId, true) {
            it.status = GroupChatStatus.TIMED_OUT
            it.error = if (lastRealText.isEmpty())
                L("No reply after 5 minutes. The prompt was sent — open the account to check the chat.", "Tidak ada balasan setelah 5 menit. Prompt sudah terkirim — buka akunnya untuk memeriksa chat.", "5 分钟后仍无回复。提示词已发送——打开账号查看聊天。")
            else L("Still working after 5 minutes, so this may be a partial reply. Open the account to see the rest.", "Masih bekerja setelah 5 menit, jadi ini mungkin balasan sebagian. Buka akunnya untuk melihat sisanya.", "5 分钟后仍在工作，所以这可能是部分回复。打开账号查看其余部分。")
        }
        return Outcome.Failed
    }

    /**
     * Injected scripts report errors in English; the known ones are
     * shown localized, anything else (a raw JS exception) passes
     * through as-is.
     */
    private fun localizeScriptError(message: String): String = when (message) {
        "No composer found for attachments" -> L(message,
            "Komposer tidak ditemukan untuk lampiran", "找不到用于附件的输入框")
        "The Muse composer did not accept the attachments" -> L(message,
            "Komposer Muse tidak menerima lampiran", "Muse 输入框未接受附件")
        "The page was refreshed or the task context was lost." -> L(message,
            "Halaman dimuat ulang atau konteks tugas hilang.", "页面已刷新或任务上下文已丢失。")
        "This account triggered an authorization confirmation. Please click Allow on the native page, then retry." ->
            L(message,
                "Akun ini memicu konfirmasi otorisasi. Klik Allow di halaman aslinya, lalu coba lagi.",
                "此账号触发了授权确认。请在原生页面点击 Allow，然后重试。")
        "Detected an authorization confirmation on the page. Please go to that account's page and click Allow." ->
            L(message,
                "Terdeteksi konfirmasi otorisasi di halaman. Buka halaman akun itu dan klik Allow.",
                "检测到页面上的授权确认。请前往该账号页面并点击 Allow。")
        "This account's sign-in has expired. Please go and sign in again." -> L(message,
            "Sesi masuk akun ini kedaluwarsa. Buka dan masuk lagi.",
            "此账号的登录已过期。请前往重新登录。")
        "This account's page has an error. Please check the proxy, or clear and sign in again." ->
            L(message,
                "Halaman akun ini error. Periksa proxy, atau bersihkan dan masuk lagi.",
                "此账号页面出错。请检查代理，或清除后重新登录。")
        "No chat input found on the current page. Please switch to that account's page to check its sign-in status." ->
            L(message,
                "Input chat tidak ditemukan di halaman saat ini. Pindah ke halaman akun itu untuk memeriksa status masuknya.",
                "当前页面找不到聊天输入框。请切换到该账号页面检查登录状态。")
        "Send failed." -> L(message, "Pengiriman gagal.", "发送失败。")
        "This account needs attention on its own page." -> L(message,
            "Akun ini perlu perhatian di halamannya sendiri.", "此账号需要在其自己的页面上处理。")
        "Reply error." -> L(message, "Error balasan.", "回复出错。")
        else -> message
    }

    private fun isTimeoutMessage(m: String): Boolean =
        m.contains("but no new reply was received") ||
            m.contains("No new reply detected after sending") ||
            m.contains("No send request detected") ||
            m.contains("sending was not triggered automatically")

    private suspend fun waitForPage(id: String, view: WebView): Boolean {
        val start = System.currentTimeMillis()
        var lastRouteReady = false
        while (System.currentTimeMillis() - start < 35_000) {
            if (!alive(id)) return false
            val url = view.url
            // Route-ready matters as much as loaded: a page loaded
            // under another account's proxy is being reloaded under
            // this account's (WebViewManager.webView), and sending
            // before that reload lands would use the old exit IP.
            val accountId = webViewsByAccount.entries
                .firstOrNull { it.value === view }?.key
            val routeReady = accountId == null || webViews.proxyRouteReady(accountId)
            lastRouteReady = routeReady
            if (routeReady && url != null &&
                (android.net.Uri.parse(url).host ?: "").endsWith("muse.ai")
            ) {
                if (view.progress >= 100) return true
                if (System.currentTimeMillis() - start > 20_000) return true
            }
            delay(250)
        }
        // Never send on a page whose route is not this account's.
        return view.url != null && lastRouteReady
    }

    private suspend fun installHooksAndWake(view: WebView) {
        view.evalJs(webViews.scripts.raf)
        view.evalJs(webViews.scripts.netHook)
        val connecting = view.evalJson(webViews.scripts.wake)?.optBoolean("connecting") == true
        delay(380)
        if (connecting) {
            for (i in 0 until 7) {
                delay(450)
                if (view.evalJson(webViews.scripts.wake)?.optBoolean("connecting") != true) break
            }
        }
    }

    private suspend fun composerHasDraft(view: WebView): Boolean =
        view.evalJson(webViews.scripts.composerDraft())?.optBoolean("draft") == true

    private suspend fun pageHasJob(view: WebView, jobId: String): Boolean =
        JsResult.asBoolean(view.evalJs(
            "Boolean(window.__museGroupJobs && window.__museGroupJobs['$jobId'])"
        ))

    private fun eligibleMembers(group: GroupChatGroup): List<Member> {
        val seen = mutableSetOf<String>()
        val out = mutableListOf<Member>()
        for (member in group.members) {
            if (!seen.add(member.accountId)) continue
            store.account(member.accountId)?.let { account ->
                val profile = if (group.isTeam) group.profileFor(member.accountId) else null
                out.add(Member(
                    account,
                    profile?.role?.ifEmpty { null } ?: member.role,
                    profile?.displayName?.trim()?.ifEmpty { null } ?: account.name
                ))
            }
        }
        return out
    }

    private fun updateMessage(
        id: String, groupId: String, messageId: String, persist: Boolean,
        mutate: (GroupChatMessage) -> Unit
    ) {
        if (!isCurrent(id)) return
        val group = store.group(groupId) ?: return
        group.messages.firstOrNull { it.id == messageId }?.let {
            mutate(it)
            if (persist) store.saveGroups()
            onUpdate()
        }
    }
}
