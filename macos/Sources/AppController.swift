import AppKit
import Foundation
import UniformTypeIdentifiers
import UserNotifications
import WebKit

private let SIDEBAR_WIDTH: CGFloat = 284
private let TOP_BAR_HEIGHT: CGFloat = 44
private let ACCOUNT_SUBBAR_HEIGHT: CGFloat = 78 // 44px main subbar + 34px quick-prompt bar
private let SPLIT_HEADER_HEIGHT: CGFloat = 32
private let SPLIT_DIVIDER_WIDTH: CGFloat = 6
private let MAX_WARM_VIEWS = 8

@MainActor
final class ShellWebView: WKWebView {
  var lastMouseDownEvent: NSEvent?

  override func mouseDown(with event: NSEvent) {
    lastMouseDownEvent = event
    super.mouseDown(with: event)
  }
}

@MainActor
private final class WeakSpaceBridgeHandler: NSObject, WKScriptMessageHandler {
  weak var controller: AppController?
  init(controller: AppController) { self.controller = controller }
  func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
    guard message.name == "museSpaceBridge", let body = message.body as? [String: Any] else { return }
    controller?.handleChildSpaceBridgeMessage(body)
  }
}

@MainActor
final class WarmMuseView: NSObject, WKNavigationDelegate, WKUIDelegate, WKDownloadDelegate {
  let accountId: String
  let webView: WKWebView
  let dataStore: WKWebsiteDataStore
  var ready: Bool = false
  var hasPaintedOnce: Bool = false
  var isForeground: Bool = false
  var bgSuspended: Bool = false
  var suspendTask: Task<Void, Never>?
  var lastUsedMs: Int64 = nowMs()
  var failRetryCount: Int = 0
  private var popupWindows: [NSWindow] = []
  private var pendingPopupWindows: Set<ObjectIdentifier> = []
  private var activeDownloads: [ObjectIdentifier: (id: String, url: URL)] = [:]
  weak var controller: AppController?

  init(accountId: String, account: MuseAccountRecord, frame: NSRect, controller: AppController) {
    self.accountId = accountId
    self.controller = controller
    let uuid = UUID(uuidString: accountId) ?? UUID()
    let store = WKWebsiteDataStore(forIdentifier: uuid)
    if let proxyUrl = account.proxyUrl, let proxyCfg = makeProxyConfiguration(from: proxyUrl) {
      store.proxyConfigurations = [proxyCfg]
    } else {
      store.proxyConfigurations = []
    }
    self.dataStore = store

    let cfg = WKWebViewConfiguration()
    cfg.websiteDataStore = store
    cfg.preferences.javaScriptCanOpenWindowsAutomatically = true
    cfg.preferences.isElementFullscreenEnabled = true
    cfg.mediaTypesRequiringUserActionForPlayback = []
    let ucc = WKUserContentController()
    if let tz = account.timezone, !tz.isEmpty {
      ucc.addUserScript(WKUserScript(source: MuseScripts.timezoneOverrideJs(tz), injectionTime: .atDocumentStart, forMainFrameOnly: false))
    }
    ucc.addUserScript(WKUserScript(source: MuseScripts.backgroundRafInitJs, injectionTime: .atDocumentStart, forMainFrameOnly: false))
    ucc.addUserScript(WKUserScript(source: MuseScripts.backgroundSuspendInitJs, injectionTime: .atDocumentStart, forMainFrameOnly: true))
    ucc.addUserScript(WKUserScript(source: MuseScripts.netHookInitJs, injectionTime: .atDocumentStart, forMainFrameOnly: true))
    ucc.addUserScript(WKUserScript(source: MuseScripts.runtimeInitJs, injectionTime: .atDocumentStart, forMainFrameOnly: true))
    ucc.addUserScript(WKUserScript(source: MuseScripts.spaceChildFrameBridgeJs(accountId: accountId), injectionTime: .atDocumentEnd, forMainFrameOnly: false, in: .defaultClient))
    ucc.add(WeakSpaceBridgeHandler(controller: controller), contentWorld: .defaultClient, name: "museSpaceBridge")
    cfg.userContentController = ucc

    self.webView = WKWebView(frame: frame, configuration: cfg)
    super.init()
    self.webView.navigationDelegate = self
    self.webView.uiDelegate = self
    self.webView.customUserAgent = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15"
    self.webView.allowsBackForwardNavigationGestures = true
  }

  func webView(_ webView: WKWebView, didCommit navigation: WKNavigation!) {
    // Reveal deferred popup window ONLY when it actually commits a real web page (never for download-only popups!)
    if webView !== self.webView,
       let win = popupWindows.first(where: { $0.contentView === webView }),
       pendingPopupWindows.remove(ObjectIdentifier(win)) != nil {
      win.makeKeyAndOrderFront(nil)
    }
  }

  func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
    if webView !== self.webView {
      if let win = popupWindows.first(where: { $0.contentView === webView }) {
        if pendingPopupWindows.remove(ObjectIdentifier(win)) != nil {
          win.makeKeyAndOrderFront(nil)
        }
        let title = (webView.title ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        if !title.isEmpty { win.title = "\(title) · Muse" }
      }
      return
    }
    ready = true
    failRetryCount = 0
    let accId = self.accountId
    controller?.emitSnapshot()
    Task { @MainActor [weak self] in
      guard let self, let ctrl = self.controller else { return }
      await ctrl.syncPluginsToView(self)
      await ctrl.probeAccountView(accId, forceQuota: false)
      // Give WebKit ~1.4s to paint its real first frame behind uiWebView, then mark hasPaintedOnce
      // so background views can safely hide (0% GPU burn in background, instant reveal on switch!)
      try? await Task.sleep(nanoseconds: 1_400_000_000)
      guard ctrl.isWarmViewCurrent(accId, view: self) else { return }
      self.hasPaintedOnce = true
      if !self.isForeground {
        ctrl.layoutWebViews()
      }
      if ctrl.accountMissingQuotaOrEmail(accId) || ctrl.isActiveAccount(accId) {
        await ctrl.probeAccountView(accId, forceQuota: ctrl.accountMissingQuotaOrEmail(accId))
      }
      if ctrl.isWarmViewCurrent(accId, view: self) && !self.isForeground {
        ctrl.scheduleBackgroundHibernate(for: self, delaySeconds: 1.5)
      }
    }
  }

  func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
    handleNavigationError(error)
  }

  func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
    handleNavigationError(error)
  }

  func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
    ready = false
    hasPaintedOnce = false
    guard let ctrl = controller else { return }
    if isForeground || ctrl.isActiveAccount(accountId) {
      webView.load(URLRequest(url: URL(string: "https://muse.ai/")!))
    } else {
      ctrl.evictBrokenWarmView(accountId, view: self)
    }
  }

  private func handleNavigationError(_ error: Error) {
    let nsErr = error as NSError
    if nsErr.domain == NSURLErrorDomain && nsErr.code == NSURLErrorCancelled { return }
    ready = false
    hasPaintedOnce = false
    guard let ctrl = controller else { return }
    if isForeground || ctrl.isActiveAccount(accountId) {
      if failRetryCount < 1 {
        failRetryCount += 1
        let accId = self.accountId
        Task { @MainActor [weak self] in
          try? await Task.sleep(nanoseconds: 1_200_000_000)
          guard let self, let c = self.controller, c.isWarmViewCurrent(accId, view: self), !self.ready else { return }
          self.webView.load(URLRequest(url: URL(string: "https://muse.ai/")!))
        }
      }
    } else {
      ctrl.evictBrokenWarmView(accountId, view: self)
    }
  }

  func webView(
    _ webView: WKWebView,
    requestMediaCapturePermissionFor origin: WKSecurityOrigin,
    initiatedByFrame frame: WKFrameInfo,
    type: WKMediaCaptureType,
    decisionHandler: @escaping @MainActor (WKPermissionDecision) -> Void
  ) {
    let host = origin.host.lowercased()
    if host == "muse.ai" || host.hasSuffix(".muse.ai") || host == "meta.com" || host.hasSuffix(".meta.com") {
      decisionHandler(.grant)
    } else {
      decisionHandler(.prompt)
    }
  }

  func webView(_ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration, for navigationAction: WKNavigationAction, windowFeatures: WKWindowFeatures) -> WKWebView? {
    let url = navigationAction.request.url
    let host = (url?.host ?? "").lowercased()
    let isMuseOrAuth = url == nil
      || url?.absoluteString == "about:blank"
      || host == "muse.ai" || host.hasSuffix(".muse.ai")
      || host == "meta.com" || host.hasSuffix(".meta.com")
      || host == "facebook.com" || host.hasSuffix(".facebook.com")
      || host.contains("google.com") || host.contains("apple.com")

    if !isMuseOrAuth, let externalUrl = url {
      NSWorkspace.shared.open(externalUrl)
      return nil
    }

    // Open Muse cloud browser / OAuth / sub-window in a real isolated popup window sharing this account's dataStore & proxy
    configuration.mediaTypesRequiringUserActionForPlayback = []
    configuration.preferences.isElementFullscreenEnabled = true
    let w = max(640, CGFloat(windowFeatures.width?.doubleValue ?? 1080))
    let h = max(520, CGFloat(windowFeatures.height?.doubleValue ?? 740))
    let popWin = NSWindow(
      contentRect: NSRect(x: 0, y: 0, width: w, height: h),
      styleMask: [.titled, .closable, .miniaturizable, .resizable],
      backing: .buffered,
      defer: false
    )
    popWin.title = "Muse · Separate Window"
    popWin.center()
    popWin.isReleasedWhenClosed = false
    let popWv = WKWebView(frame: popWin.contentView?.bounds ?? NSRect(x: 0, y: 0, width: w, height: h), configuration: configuration)
    popWv.autoresizingMask = [.width, .height]
    popWv.customUserAgent = webView.customUserAgent
    popWv.navigationDelegate = self
    popWv.uiDelegate = self
    // Keep popup hidden until didCommit proves it's a real webpage (not a target="_blank" file download!)
    // so downloading files NEVER flashes or leaves behind a blank white "Muse · Separate Window"!
    popWin.contentView = popWv
    popupWindows.removeAll { !$0.isVisible && !pendingPopupWindows.contains(ObjectIdentifier($0)) }
    popupWindows.append(popWin)
    pendingPopupWindows.insert(ObjectIdentifier(popWin))
    // If opened with about:blank or JS window.open() without an immediate URL, reveal after a brief check
    // only if it wasn't immediately converted into a download.
    if url == nil || url?.absoluteString == "about:blank" {
      Task { @MainActor [weak self, weak popWin, weak popWv] in
        try? await Task.sleep(nanoseconds: 450_000_000)
        guard let self, let popWin, let popWv else { return }
        if self.pendingPopupWindows.contains(ObjectIdentifier(popWin)) && !popWv.isLoading {
          let cur = popWv.url?.absoluteString ?? ""
          if !cur.isEmpty && cur != "about:blank" {
            self.pendingPopupWindows.remove(ObjectIdentifier(popWin))
            popWin.makeKeyAndOrderFront(nil)
          }
        }
      }
    }
    return popWv
  }

  private func closeDownloadOnlyPopupIfNeeded(_ webView: WKWebView) {
    guard webView !== self.webView,
          let win = popupWindows.first(where: { $0.contentView === webView }) else { return }
    let key = ObjectIdentifier(win)
    if pendingPopupWindows.remove(key) != nil || (webView.url?.absoluteString ?? "").isEmpty || webView.url?.absoluteString == "about:blank" {
      win.orderOut(nil)
      win.close()
      popupWindows.removeAll { $0 === win }
    }
  }

  func webViewDidClose(_ webView: WKWebView) {
    if let win = popupWindows.first(where: { $0.contentView === webView }) {
      pendingPopupWindows.remove(ObjectIdentifier(win))
      win.close()
      popupWindows.removeAll { $0 === win }
    }
  }

  // MARK: - Native File Upload Picker (<input type="file">)

  func webView(
    _ webView: WKWebView,
    runOpenPanelWith parameters: WKOpenPanelParameters,
    initiatedByFrame frame: WKFrameInfo,
    completionHandler: @escaping @MainActor ([URL]?) -> Void
  ) {
    let panel = NSOpenPanel()
    panel.canChooseFiles = true
    panel.canChooseDirectories = parameters.allowsDirectories
    panel.allowsMultipleSelection = parameters.allowsMultipleSelection
    panel.resolvesAliases = true

    let finish: @MainActor (NSApplication.ModalResponse) -> Void = { [weak webView] resp in
      let urls = resp == .OK ? panel.urls : nil
      completionHandler(urls)
      guard let webView else { return }
      if let win = webView.window {
        win.makeKeyAndOrderFront(nil)
        win.makeFirstResponder(webView)
      }
      if urls != nil {
        Task { @MainActor [weak webView] in
          try? await Task.sleep(nanoseconds: 120_000_000)
          guard let webView else { return }
          webView.needsLayout = true
          webView.needsDisplay = true
          _ = try? await webView.evaluateJavaScript(MuseScripts.foregroundResumeReflowJs)
        }
      }
    }

    if let win = webView.window ?? controller?.mainWindow {
      panel.beginSheetModal(for: win) { resp in
        Task { @MainActor in finish(resp) }
      }
    } else {
      panel.begin { resp in
        Task { @MainActor in finish(resp) }
      }
    }
  }

  // MARK: - Native File / Media / Image Downloads (Saves to ~/Downloads)

  func webView(
    _ webView: WKWebView,
    decidePolicyFor navigationAction: WKNavigationAction,
    decisionHandler: @escaping @MainActor (WKNavigationActionPolicy) -> Void
  ) {
    if navigationAction.shouldPerformDownload {
      decisionHandler(.download)
      return
    }
    decisionHandler(.allow)
  }

  func webView(
    _ webView: WKWebView,
    decidePolicyFor navigationResponse: WKNavigationResponse,
    decisionHandler: @escaping @MainActor (WKNavigationResponsePolicy) -> Void
  ) {
    if let http = navigationResponse.response as? HTTPURLResponse,
       let cd = http.value(forHTTPHeaderField: "Content-Disposition")?.lowercased(),
       cd.contains("attachment") {
      decisionHandler(.download)
      return
    }
    if !navigationResponse.canShowMIMEType {
      decisionHandler(.download)
      return
    }
    decisionHandler(.allow)
  }

  func webView(_ webView: WKWebView, navigationAction: WKNavigationAction, didBecome download: WKDownload) {
    download.delegate = self
    closeDownloadOnlyPopupIfNeeded(webView)
  }

  func webView(_ webView: WKWebView, navigationResponse: WKNavigationResponse, didBecome download: WKDownload) {
    download.delegate = self
    closeDownloadOnlyPopupIfNeeded(webView)
  }

  private func uniqueDownloadsDestination(suggestedFilename: String) -> URL {
    let downloadsDir = FileManager.default.urls(for: .downloadsDirectory, in: .userDomainMask).first
      ?? FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Downloads", isDirectory: true)
    try? FileManager.default.createDirectory(at: downloadsDir, withIntermediateDirectories: true)

    let raw = suggestedFilename.trimmingCharacters(in: .whitespacesAndNewlines)
    let safeName = (raw.isEmpty ? "muse-file-\(nowMs())" : raw)
      .replacingOccurrences(of: "/", with: "_")
      .replacingOccurrences(of: ":", with: "_")

    var candidate = downloadsDir.appendingPathComponent(safeName)
    if !FileManager.default.fileExists(atPath: candidate.path) {
      return candidate
    }
    let ext = candidate.pathExtension
    let base = ext.isEmpty ? safeName : String(safeName.dropLast(ext.count + 1))
    var n = 1
    while FileManager.default.fileExists(atPath: candidate.path) && n < 999 {
      let nextName = ext.isEmpty ? "\(base) (\(n))" : "\(base) (\(n)).\(ext)"
      candidate = downloadsDir.appendingPathComponent(nextName)
      n += 1
    }
    return candidate
  }

  func download(
    _ download: WKDownload,
    decideDestinationUsing response: URLResponse,
    suggestedFilename: String,
    completionHandler: @escaping @MainActor (URL?) -> Void
  ) {
    let dest = uniqueDownloadsDestination(suggestedFilename: suggestedFilename)
    let dlId = UUID().uuidString.lowercased()
    activeDownloads[ObjectIdentifier(download)] = (id: dlId, url: dest)
    let expected = max(response.expectedContentLength, download.progress.totalUnitCount)
    controller?.registerDownload(
      id: dlId,
      download: download,
      filename: dest.lastPathComponent,
      path: dest.path,
      totalBytes: expected > 0 ? expected : 0
    )
    completionHandler(dest)
  }

  func downloadDidFinish(_ download: WKDownload) {
    let key = ObjectIdentifier(download)
    guard let info = activeDownloads.removeValue(forKey: key) else { return }
    controller?.completeDownload(id: info.id, url: info.url)
  }

  func download(_ download: WKDownload, didFailWithError error: Error, resumeData: Data?) {
    let key = ObjectIdentifier(download)
    guard let info = activeDownloads.removeValue(forKey: key) else {
      controller?.handleDownloadFailed(message: error.localizedDescription)
      return
    }
    controller?.failDownload(id: info.id, message: error.localizedDescription)
  }
}

@MainActor
private final class MobileMirrorView: NSObject, WKNavigationDelegate {
  let accountId: String
  let webView: WKWebView
  var ready: Bool = false
  var lastUsedMs: Int64 = nowMs()
  var openedSpacesOnce: Bool = false

  init(accountId: String, account: MuseAccountRecord, frame: NSRect) {
    self.accountId = accountId
    let uuid = UUID(uuidString: accountId) ?? UUID()
    let store = WKWebsiteDataStore(forIdentifier: uuid)
    if let proxyUrl = account.proxyUrl, let proxyCfg = makeProxyConfiguration(from: proxyUrl) {
      store.proxyConfigurations = [proxyCfg]
    } else {
      store.proxyConfigurations = []
    }
    let cfg = WKWebViewConfiguration()
    cfg.websiteDataStore = store
    cfg.preferences.javaScriptCanOpenWindowsAutomatically = true
    cfg.mediaTypesRequiringUserActionForPlayback = []
    let ucc = WKUserContentController()
    if let tz = account.timezone, !tz.isEmpty {
      ucc.addUserScript(WKUserScript(source: MuseScripts.timezoneOverrideJs(tz), injectionTime: .atDocumentStart, forMainFrameOnly: false))
    }
    ucc.addUserScript(WKUserScript(source: MuseScripts.backgroundRafInitJs, injectionTime: .atDocumentStart, forMainFrameOnly: false))
    // Inject into isolated .defaultClient world so CSP/sandbox on Muse Space iframes NEVER blocks tap/scroll handlers!
    ucc.addUserScript(WKUserScript(source: MuseScripts.mobileMirrorChildFrameJs, injectionTime: .atDocumentStart, forMainFrameOnly: false, in: .defaultClient))
    cfg.userContentController = ucc

    self.webView = WKWebView(frame: frame, configuration: cfg)
    super.init()
    self.webView.navigationDelegate = self
    self.webView.customUserAgent = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.15.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1"
    self.webView.load(URLRequest(url: URL(string: "https://muse.ai/")!))
  }

  func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
    ready = true
  }
}

@MainActor
final class AppController: NSObject, NSApplicationDelegate, NSWindowDelegate, WKScriptMessageHandlerWithReply, WKNavigationDelegate, WKUIDelegate, UNUserNotificationCenterDelegate {
  private var window: NSWindow!
  var mainWindow: NSWindow? { window }
  private var containerView: NSView!
  private var uiWebView: ShellWebView!
  private var hudToast = NativeHudToastView(frame: .zero)
  private var statusItem: NSStatusItem?
  private var trayToggleItem: NSMenuItem?
  private var trayUpdateItem: NSMenuItem?
  private var trayQuitItem: NSMenuItem?
  private var menuAboutItem: NSMenuItem?
  private var menuCheckUpdatesItem: NSMenuItem?
  private var menuHideItem: NSMenuItem?
  private var menuQuitItem: NSMenuItem?
  private var editMenuRef: NSMenu?
  private var editMenuItems: [NSMenuItem] = []
  private var accountMenuRef: NSMenu?
  private var accountSwitchItems: [NSMenuItem] = []
  private var menuPrevAccountItem: NSMenuItem?
  private var menuNextAccountItem: NSMenuItem?

  private let userDataDir: URL
  private let storeUrl: URL
  private let skillsDir: URL
  private var store: MuseStoreFile

  private var activeSection: String = "dashboard"
  private var activeAccountId: String?
  private var activeGroupId: String?
  private var modalOpen: Bool = false
  private var sidebarCollapsed: Bool = false
  private var miniMode: Bool = false
  private var preMiniFrame: NSRect?
  private var splitSecondaryAccountId: String? = nil
  private var splitRatio: CGFloat = 0.5
  private var notice: String?
  private var updateState: UpdateState = UpdateState.initial(
    currentVersion: (Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String) ?? "1.1.0"
  )

  private var warmPool: [String: WarmMuseView] = [:]
  private var accountErrors: [String: String] = [:]
  // Plain-text upstream error page retries per account: (attempts, last attempt ms).
  private var upstreamRetries: [String: (attempts: Int, lastMs: Int64)] = [:]
  private var accountBotStates: [String: String] = [:]
  private var syncingAccountIds: Set<String> = []
  private var typedEmailHints: [String: String] = [:]
  private var busyMembers: Set<String> = []
  private var inFlightGroupCounts: [String: Int] = [:]
  private var activeMemberTurns: Set<String> = []
  private var cooldownUntilMs: [String: Int64] = [:]
  private var lastAssignedMs: [String: Int64] = [:]
  private var stickyChannelAccount: [String: MemberKey] = [:]
  private var groupContextSynced: [String: String] = [:]

  private var probeTimer: Timer?
  private var probeTickCount: Int = 0
  private var silentSyncTimer: Timer?
  private var updateCheckTimer: Timer?
  private var downloadProgressTimer: Timer?
  private var downloadItems: [DownloadItemRecord] = []
  private var liveDownloads: [String: WKDownload] = [:]
  private var relayService: RelayService?
  private var relayState: RelayState = RelayState.idle()
  private var relayActiveUntilMs: [String: Int64] = [:]
  private var relayCleanupTask: Task<Void, Never>?
  private var childSpaceFrames: [String: [String: [String: Any]]] = [:]
  private var lastOpenedSpaceKey: [String: String] = [:]
  private var mobileMirrorWindow: NSWindow?
  private var mobileMirrorContainer: NSView?
  private var mobileMirrorPool: [String: MobileMirrorView] = [:]
  private var activeMobileMirrorAccountId: String?
  private var metaEmailProbedAtMs: [String: Int64] = [:]
  private var metaEmailProbeInflight: Set<String> = []
  private var coldSyncInflight: Bool = false
  private var prewarmInflight: Bool = false
  private var mouseDownMonitor: Any?
  private var lastWindowMouseDown: NSEvent?
  private var isQuitting = false

  override init() {
    let appSupport = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first!
    self.userDataDir = appSupport.appendingPathComponent("MuseSwitcher", isDirectory: true)
    self.storeUrl = userDataDir.appendingPathComponent("muse-switcher-store.json")
    self.skillsDir = userDataDir.appendingPathComponent("skills", isDirectory: true)
    try? FileManager.default.createDirectory(at: skillsDir, withIntermediateDirectories: true)
    self.store = StorePersistence.load(from: storeUrl)
    super.init()

    if let last = store.lastActiveAccountId, store.accounts.contains(where: { $0.id == last }) {
      self.activeAccountId = last
    } else {
      self.activeAccountId = store.accounts.first?.id
    }
    self.activeGroupId = store.groupChats.first?.id
  }

  func applicationDidFinishLaunching(_ notification: Notification) {
    setupMainMenu()
    setupTray()
    applyUiLanguage(store.settings.uiLanguage)
    setupNotifications()
    setupMainWindow()
    startTimers()
    setupRelayService()

    if let accId = activeAccountId {
      Task { @MainActor in
        _ = try? await ensureAccountView(accId, foreground: true)
        layoutWebViews()
      }
    }

    // Startup: refresh cookie expiry immediately; give the foreground account 4s of full network/CPU priority
    // before gently prewarming eligible peers and syncing any remaining missing cold metadata.
    Task { @MainActor [weak self] in
      guard let self else { return }
      await self.refreshAllCookieExpiries()
      try? await Task.sleep(nanoseconds: 4_000_000_000)
      guard !self.isQuitting else { return }
      await self.prewarmEligibleColdAccounts()
      await self.ensureAutoApproveViews(forceRotate: false)
      try? await Task.sleep(nanoseconds: 5_000_000_000)
      guard !self.isQuitting else { return }
      await self.syncMissingColdAccounts()
    }

    if store.settings.autoCheckUpdates {
      Task { @MainActor [weak self] in
        try? await Task.sleep(nanoseconds: 3_500_000_000)
        guard let self, !self.isQuitting else { return }
        await self.performUpdateCheck(silent: true)
      }
    }
  }

  func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
    !store.settings.minimizeToTray
  }

  func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
    if !flag { window.makeKeyAndOrderFront(nil) }
    return true
  }

  func applicationWillTerminate(_ notification: Notification) {
    isQuitting = true
    probeTimer?.invalidate()
    silentSyncTimer?.invalidate()
    updateCheckTimer?.invalidate()
    downloadProgressTimer?.invalidate()
    relayService?.stop()
    if let mon = mouseDownMonitor {
      NSEvent.removeMonitor(mon)
      mouseDownMonitor = nil
    }
  }

  func windowShouldClose(_ sender: NSWindow) -> Bool {
    if !isQuitting && store.settings.minimizeToTray {
      window.orderOut(nil)
      return false
    }
    return true
  }

  func windowDidResize(_ notification: Notification) {
    positionTrafficLights()
    layoutWebViews()
  }

  func windowDidEndLiveResize(_ notification: Notification) {
    positionTrafficLights()
  }

  func windowDidEnterFullScreen(_ notification: Notification) {
    syncFullscreenStateToUI()
  }

  func windowDidExitFullScreen(_ notification: Notification) {
    syncFullscreenStateToUI()
  }

  // In fullscreen macOS hides the traffic lights, so the web UI no longer
  // needs the 84px left clearance in .topbar — without this the toggle and
  // brand sit 84px from the left edge instead of docking to the corner.
  private func syncFullscreenStateToUI() {
    let value = window.styleMask.contains(.fullScreen) ? "true" : "false"
    uiWebView?.evaluateJavaScript(
      "document.documentElement.dataset.fullscreen = '\(value)';",
      completionHandler: nil
    )
  }

  // MARK: - WKUIDelegate (Native macOS confirm / alert dialogs for UI WebView)

  func webView(
    _ webView: WKWebView,
    runJavaScriptAlertPanelWithMessage message: String,
    initiatedByFrame frame: WKFrameInfo,
    completionHandler: @escaping @MainActor () -> Void
  ) {
    let alert = NSAlert()
    alert.messageText = "Muse Switcher"
    alert.informativeText = message
    alert.alertStyle = .informational
    alert.addButton(withTitle: "OK")
    if let win = window {
      alert.beginSheetModal(for: win) { _ in completionHandler() }
    } else {
      alert.runModal()
      completionHandler()
    }
  }

  func webView(
    _ webView: WKWebView,
    runJavaScriptConfirmPanelWithMessage message: String,
    initiatedByFrame frame: WKFrameInfo,
    completionHandler: @escaping @MainActor (Bool) -> Void
  ) {
    let alert = NSAlert()
    alert.messageText = uiText(en: "Please confirm", id: "Konfirmasi", zh: "请确认")
    alert.informativeText = message
    alert.alertStyle = .warning
    alert.addButton(withTitle: "OK")
    alert.addButton(withTitle: uiText(en: "Cancel", id: "Batal", zh: "取消"))
    if let win = window {
      alert.beginSheetModal(for: win) { resp in
        completionHandler(resp == .alertFirstButtonReturn)
      }
    } else {
      let resp = alert.runModal()
      completionHandler(resp == .alertFirstButtonReturn)
    }
  }

  private func positionTrafficLights() {
    let buttons: [NSWindow.ButtonType] = [.closeButton, .miniaturizeButton, .zoomButton]
    let xs: [CGFloat] = [16, 36, 56]
    for (idx, kind) in buttons.enumerated() {
      guard let btn = window?.standardWindowButton(kind) else { continue }
      var f = btn.frame
      f.origin.x = xs[idx]
      f.origin.y = 1
      btn.setFrameOrigin(f.origin)
    }
  }

  // MARK: - Window, Menu & Tray

  private func setupMainMenu() {
    let mainMenu = NSMenu()

    let appMenuItem = NSMenuItem()
    let appMenu = NSMenu(title: "Muse Switcher")
    menuAboutItem = appMenu.addItem(withTitle: "About Muse Switcher", action: #selector(NSApplication.orderFrontStandardAboutPanel(_:)), keyEquivalent: "")
    let checkUpdItem = NSMenuItem(title: "Check for Updates…", action: #selector(handleMenuCheckUpdates), keyEquivalent: "")
    checkUpdItem.target = self
    appMenu.addItem(checkUpdItem)
    menuCheckUpdatesItem = checkUpdItem
    appMenu.addItem(.separator())
    menuHideItem = appMenu.addItem(withTitle: "Hide Muse Switcher", action: #selector(NSApplication.hide(_:)), keyEquivalent: "h")
    appMenu.addItem(.separator())
    let quitItem = NSMenuItem(title: "Quit Muse Switcher", action: #selector(quitApp), keyEquivalent: "q")
    quitItem.target = self
    appMenu.addItem(quitItem)
    menuQuitItem = quitItem
    appMenuItem.submenu = appMenu
    mainMenu.addItem(appMenuItem)

    let editMenuItem = NSMenuItem()
    let editMenu = NSMenu(title: "Edit")
    editMenuRef = editMenu
    editMenuItems = [
      editMenu.addItem(withTitle: "Undo", action: Selector(("undo:")), keyEquivalent: "z"),
      editMenu.addItem(withTitle: "Redo", action: Selector(("redo:")), keyEquivalent: "Z"),
    ]
    editMenu.addItem(.separator())
    editMenuItems += [
      editMenu.addItem(withTitle: "Cut", action: #selector(NSText.cut(_:)), keyEquivalent: "x"),
      editMenu.addItem(withTitle: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "c"),
      editMenu.addItem(withTitle: "Paste", action: #selector(NSText.paste(_:)), keyEquivalent: "v"),
      editMenu.addItem(withTitle: "Select All", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a"),
    ]
    editMenuItem.submenu = editMenu
    mainMenu.addItem(editMenuItem)

    let switchMenuItem = NSMenuItem()
    let switchMenu = NSMenu(title: "Account")
    accountMenuRef = switchMenu
    for idx in 1...9 {
      let item = NSMenuItem(title: "Switch to Account \(idx)", action: #selector(handleShortcutSwitch(_:)), keyEquivalent: "\(idx)")
      item.tag = idx
      item.target = self
      switchMenu.addItem(item)
      accountSwitchItems.append(item)
    }
    switchMenu.addItem(.separator())
    let prevItem = NSMenuItem(title: "Previous Account", action: #selector(handleShortcutPrev), keyEquivalent: "[")
    prevItem.target = self
    switchMenu.addItem(prevItem)
    menuPrevAccountItem = prevItem
    let nextItem = NSMenuItem(title: "Next Account", action: #selector(handleShortcutNext), keyEquivalent: "]")
    nextItem.target = self
    switchMenu.addItem(nextItem)
    menuNextAccountItem = nextItem
    switchMenuItem.submenu = switchMenu
    mainMenu.addItem(switchMenuItem)

    NSApp.mainMenu = mainMenu
  }

  @objc private func quitApp() {
    isQuitting = true
    NSApp.terminate(nil)
  }

  @objc private func handleMenuCheckUpdates() {
    Task { @MainActor in
      await performUpdateCheck(silent: false)
    }
  }

  private func currentAppVersion() -> String {
    (Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String) ?? "1.1.0"
  }

  @discardableResult
  func performUpdateCheck(silent: Bool) async -> ManagerSnapshot {
    if updateState.status == "downloading" || updateState.status == "installing" {
      return makeSnapshot()
    }
    let ver = currentAppVersion()
    updateState.status = "checking"
    updateState.currentVersion = ver
    updateState.message = "Checking GitHub for the latest version…"
    emitSnapshot()

    let res = await fetchLatestGithubRelease(currentVersion: ver)
    updateState = res
    if !silent {
      if res.hasUpdate {
        notice = "New version v\(res.latestVersion ?? "") available. Click \"Update\" at the top to install it automatically"
      } else if res.status == "up_to_date" {
        notice = "You already have the latest version v\(ver)"
      } else if let msg = res.message {
        notice = msg
      }
    }
    let snap = makeSnapshot()
    emitSnapshot(snap)
    return snap
  }

  func performAutoInstallUpdate() async throws -> ManagerSnapshot {
    guard updateState.hasUpdate, let dlUrl = updateState.downloadUrl, !dlUrl.isEmpty else {
      throw AppError("No new version is available to install automatically. Check for updates first")
    }
    guard updateState.status != "downloading" && updateState.status != "installing" else {
      return makeSnapshot()
    }

    let ver = currentAppVersion()
    let expectedSize = updateState.assetSize
    updateState.status = "downloading"
    updateState.progress = 0.02
    updateState.message = "Preparing to download the update…"
    emitSnapshot()

    do {
      let prepared = try await downloadAndPrepareAutoUpdate(
        downloadUrl: dlUrl,
        expectedSize: expectedSize,
        currentVersion: ver
      ) { [weak self] status, progress, msg in
        Task { @MainActor [weak self] in
          guard let self else { return }
          self.updateState.status = status
          self.updateState.progress = progress
          self.updateState.message = msg
          self.emitSnapshot()
        }
      }

      updateState.status = "installing"
      updateState.progress = 1.0
      updateState.message = "Replacing with the new version and restarting automatically…"
      notice = "Updating to v\(updateState.latestVersion ?? ""). The app will restart automatically…"
      let snap = makeSnapshot()
      emitSnapshot(snap)

      try spawnSwapAndRelaunchHelper(scriptArgs: prepared.scriptArgs)
      DispatchQueue.main.asyncAfter(deadline: .now() + 0.45) { [weak self] in
        self?.quitApp()
      }
      return snap
    } catch {
      updateState.status = "error"
      updateState.progress = 0
      updateState.message = error.localizedDescription
      emitSnapshot()
      throw error
    }
  }

  @objc private func handleShortcutSwitch(_ sender: NSMenuItem) {
    let idx = sender.tag - 1
    guard idx >= 0 && idx < store.accounts.count else { return }
    let accId = store.accounts[idx].id
    Task { @MainActor in _ = try? await selectAccount(accId) }
  }

  @objc private func handleShortcutPrev() { switchByOffset(-1) }
  @objc private func handleShortcutNext() { switchByOffset(1) }

  private func switchByOffset(_ delta: Int) {
    guard !store.accounts.isEmpty else { return }
    let cur = store.accounts.firstIndex(where: { $0.id == activeAccountId }) ?? 0
    let next = (cur + delta + store.accounts.count) % store.accounts.count
    let accId = store.accounts[next].id
    Task { @MainActor in _ = try? await selectAccount(accId) }
  }

  private func makeVectorTrayIcon() -> NSImage {
    let size = NSSize(width: 18, height: 18)
    let img = NSImage(size: size, flipped: false) { rect in
      guard let ctx = NSGraphicsContext.current?.cgContext else { return false }
      ctx.setAllowsAntialiasing(true)
      ctx.setShouldAntialias(true)

      // Option A: Stacked multi-account card silhouette with the official Muse cursive 'm' cut out of the front card.
      // 1) Back card peeking out top-right (AppKit bottom-left origin: high x, high y)
      let backPath = CGMutablePath()
      backPath.move(to: CGPoint(x: 5.8, y: 15.8))
      backPath.addLine(to: CGPoint(x: 13.8, y: 15.8))
      backPath.addArc(
        tangent1End: CGPoint(x: 16.4, y: 15.8),
        tangent2End: CGPoint(x: 16.4, y: 13.2),
        radius: 2.5
      )
      backPath.addLine(to: CGPoint(x: 16.4, y: 5.8))
      ctx.addPath(backPath)
      ctx.setStrokeColor(NSColor.black.cgColor)
      ctx.setLineWidth(1.45)
      ctx.setLineCap(.round)
      ctx.setLineJoin(.round)
      ctx.strokePath()

      // 2) Solid rounded front card
      let cardRect = CGRect(x: 1.5, y: 1.7, width: 12.2, height: 11.8)
      let cardPath = CGPath(roundedRect: cardRect, cornerWidth: 2.8, cornerHeight: 2.8, transform: nil)
      ctx.addPath(cardPath)
      ctx.setFillColor(NSColor.black.cgColor)
      ctx.fillPath()

      // 3) Knock out the official Muse cursive 'm' inside the front card
      let box = CGRect(x: 2.85, y: 4.15, width: 9.5, height: 6.9)
      func pt(_ nx: CGFloat, _ ny: CGFloat) -> CGPoint {
        CGPoint(x: box.minX + nx * box.width, y: box.maxY - ny * box.height)
      }

      let mPath = CGMutablePath()
      mPath.move(to: pt(0.03, 0.42))
      mPath.addCurve(to: pt(0.22, 0.12), control1: pt(0.08, 0.25), control2: pt(0.16, 0.12))
      mPath.addCurve(to: pt(0.16, 0.86), control1: pt(0.26, 0.12), control2: pt(0.17, 0.62))
      mPath.addCurve(to: pt(0.51, 0.17), control1: pt(0.22, 0.66), control2: pt(0.41, 0.17))
      mPath.addCurve(to: pt(0.45, 0.86), control1: pt(0.56, 0.17), control2: pt(0.46, 0.64))
      mPath.addCurve(to: pt(0.79, 0.26), control1: pt(0.51, 0.66), control2: pt(0.70, 0.26))
      mPath.addCurve(to: pt(0.75, 0.84), control1: pt(0.84, 0.26), control2: pt(0.73, 0.68))
      mPath.addCurve(to: pt(0.97, 0.56), control1: pt(0.78, 0.90), control2: pt(0.90, 0.72))

      ctx.saveGState()
      ctx.setBlendMode(.clear)
      ctx.addPath(mPath)
      ctx.setLineWidth(1.38)
      ctx.setLineCap(.round)
      ctx.setLineJoin(.round)
      ctx.strokePath()
      ctx.restoreGState()
      return true
    }
    img.isTemplate = true
    return img
  }

  private func setupTray() {
    let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
    item.button?.image = makeVectorTrayIcon()
    item.button?.imageScaling = .scaleProportionallyDown
    item.button?.toolTip = "Muse Switcher"
    let menu = NSMenu()
    let toggleItem = NSMenuItem(title: "Show / Hide Muse Switcher", action: #selector(toggleWindow), keyEquivalent: "")
    toggleItem.target = self
    menu.addItem(toggleItem)
    trayToggleItem = toggleItem
    let updateItem = NSMenuItem(title: "Check for Updates…", action: #selector(handleMenuCheckUpdates), keyEquivalent: "")
    updateItem.target = self
    menu.addItem(updateItem)
    trayUpdateItem = updateItem
    menu.addItem(.separator())
    let quitItem = NSMenuItem(title: "Quit Muse Switcher", action: #selector(quitApp), keyEquivalent: "q")
    quitItem.target = self
    menu.addItem(quitItem)
    trayQuitItem = quitItem
    item.menu = menu
    self.statusItem = item
  }

  private func uiText(en: String, id: String, zh: String) -> String {
    switch store.settings.uiLanguage {
    case "id-ID": return id
    case "zh-CN": return zh
    default: return en
    }
  }

  // Tray and main menu follow the renderer's language, same labels as
  // the Tauri tray on Linux/Windows.
  private func applyUiLanguage(_ lang: String) {
    let show = lang == "zh-CN" ? "显示 / 隐藏 Muse Switcher"
      : lang == "id-ID" ? "Tampilkan / sembunyikan Muse Switcher"
      : "Show / Hide Muse Switcher"
    let check = lang == "zh-CN" ? "检查更新…"
      : lang == "id-ID" ? "Cek pembaruan…"
      : "Check for Updates…"
    let quit = lang == "zh-CN" ? "退出 Muse Switcher"
      : lang == "id-ID" ? "Keluar dari Muse Switcher"
      : "Quit Muse Switcher"
    trayToggleItem?.title = show
    trayUpdateItem?.title = check
    trayQuitItem?.title = quit
    menuCheckUpdatesItem?.title = check
    menuQuitItem?.title = quit
    menuAboutItem?.title = lang == "zh-CN" ? "关于 Muse Switcher"
      : lang == "id-ID" ? "Tentang Muse Switcher" : "About Muse Switcher"
    menuHideItem?.title = lang == "zh-CN" ? "隐藏 Muse Switcher"
      : lang == "id-ID" ? "Sembunyikan Muse Switcher" : "Hide Muse Switcher"
    editMenuRef?.title = lang == "zh-CN" ? "编辑" : "Edit"
    let editTitles = lang == "zh-CN"
      ? ["撤销", "重做", "剪切", "复制", "粘贴", "全选"]
      : lang == "id-ID"
        ? ["Urungkan", "Ulangi", "Potong", "Salin", "Tempel", "Pilih Semua"]
        : ["Undo", "Redo", "Cut", "Copy", "Paste", "Select All"]
    for (item, title) in zip(editMenuItems, editTitles) { item.title = title }
    accountMenuRef?.title = lang == "zh-CN" ? "账号" : lang == "id-ID" ? "Akun" : "Account"
    for item in accountSwitchItems {
      item.title = lang == "zh-CN" ? "切换到账号 \(item.tag)"
        : lang == "id-ID" ? "Pindah ke Akun \(item.tag)"
        : "Switch to Account \(item.tag)"
    }
    menuPrevAccountItem?.title = lang == "zh-CN" ? "上一个账号"
      : lang == "id-ID" ? "Akun Sebelumnya" : "Previous Account"
    menuNextAccountItem?.title = lang == "zh-CN" ? "下一个账号"
      : lang == "id-ID" ? "Akun Berikutnya" : "Next Account"
    updateTrayTooltip()
  }

  private func setupNotifications() {
    guard Bundle.main.bundleURL.pathExtension == "app", Bundle.main.bundleIdentifier != nil else { return }
    let center = UNUserNotificationCenter.current()
    center.delegate = self
    center.requestAuthorization(options: [.alert, .sound]) { _, _ in }
  }

  private func postDesktopNotification(title: String, body: String, accountId: String) {
    guard store.settings.desktopNotifications,
          Bundle.main.bundleURL.pathExtension == "app",
          Bundle.main.bundleIdentifier != nil else { return }
    let content = UNMutableNotificationContent()
    content.title = title
    content.body = body
    content.sound = .default
    content.userInfo = ["accountId": accountId]
    let req = UNNotificationRequest(identifier: "muse-\(accountId)-\(nowMs())", content: content, trigger: nil)
    UNUserNotificationCenter.current().add(req, withCompletionHandler: nil)
  }

  nonisolated func userNotificationCenter(
    _ center: UNUserNotificationCenter,
    willPresent notification: UNNotification,
    withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void
  ) {
    completionHandler([.banner, .sound])
  }

  func registerDownload(id: String, download: WKDownload, filename: String, path: String, totalBytes: Int64) {
    liveDownloads[id] = download
    let item = DownloadItemRecord(
      id: id,
      filename: filename,
      path: path,
      receivedBytes: max(0, download.progress.completedUnitCount),
      totalBytes: max(0, totalBytes),
      status: "downloading",
      error: nil,
      updatedAtMs: nowMs()
    )
    downloadItems.insert(item, at: 0)
    if downloadItems.count > 12 {
      downloadItems = Array(downloadItems.prefix(12))
    }
    startDownloadProgressTimerIfNeeded()
    emitSnapshot()
    // When sidebar is visible, the Telegram-style bottom-left pill cleanly shows live progress without
    // overlapping Muse's composer; when sidebar is collapsed, show the floating HUD indicator instead.
    if sidebarCollapsed {
      handleDownloadStarted(filename: filename)
    }
  }

  func completeDownload(id: String, url: URL) {
    liveDownloads.removeValue(forKey: id)
    if liveDownloads.isEmpty {
      downloadProgressTimer?.invalidate()
    relayService?.stop()
      downloadProgressTimer = nil
    }
    let finalSize = (try? FileManager.default.attributesOfItem(atPath: url.path)[.size] as? NSNumber)?.int64Value ?? 0
    if let idx = downloadItems.firstIndex(where: { $0.id == id }) {
      let knownTotal = max(downloadItems[idx].totalBytes, finalSize)
      downloadItems[idx].receivedBytes = knownTotal > 0 ? knownTotal : downloadItems[idx].receivedBytes
      downloadItems[idx].totalBytes = knownTotal
      downloadItems[idx].status = "done"
      downloadItems[idx].error = nil
      downloadItems[idx].updatedAtMs = nowMs()
    }
    emitSnapshot()
    handleDownloadSaved(url: url)
  }

  func failDownload(id: String, message: String) {
    liveDownloads.removeValue(forKey: id)
    if liveDownloads.isEmpty {
      downloadProgressTimer?.invalidate()
    relayService?.stop()
      downloadProgressTimer = nil
    }
    if let idx = downloadItems.firstIndex(where: { $0.id == id }) {
      if downloadItems[idx].status != "canceled" {
        downloadItems[idx].status = "error"
        downloadItems[idx].error = message
        downloadItems[idx].updatedAtMs = nowMs()
      }
    }
    emitSnapshot()
    handleDownloadFailed(message: message)
  }

  private func startDownloadProgressTimerIfNeeded() {
    guard downloadProgressTimer == nil, !liveDownloads.isEmpty else { return }
    downloadProgressTimer = Timer.scheduledTimer(withTimeInterval: 0.16, repeats: true) { [weak self] _ in
      Task { @MainActor [weak self] in
        guard let self else { return }
        if self.liveDownloads.isEmpty {
          self.downloadProgressTimer?.invalidate()
          self.downloadProgressTimer = nil
          return
        }
        var changed = false
        for (id, dl) in self.liveDownloads {
          guard let idx = self.downloadItems.firstIndex(where: { $0.id == id }) else { continue }
          var rec = max(0, dl.progress.completedUnitCount)
          let tot = max(self.downloadItems[idx].totalBytes, max(0, dl.progress.totalUnitCount))
          if rec == 0, let attrs = try? FileManager.default.attributesOfItem(atPath: self.downloadItems[idx].path),
             let sz = (attrs[.size] as? NSNumber)?.int64Value, sz > 0 {
            rec = sz
          }
          if tot > 0 && rec > tot { rec = tot }
          if self.downloadItems[idx].receivedBytes != rec || self.downloadItems[idx].totalBytes != tot {
            self.downloadItems[idx].receivedBytes = rec
            self.downloadItems[idx].totalBytes = tot
            self.downloadItems[idx].updatedAtMs = nowMs()
            changed = true
          }
        }
        if changed {
          self.emitSnapshot()
        }
      }
    }
  }

  func handleDownloadStarted(filename: String) {
    guard let containerView else { return }
    hudToast.show(
      kind: .downloading,
      title: "Downloading file…",
      subtitle: filename,
      revealURL: nil,
      autoDismissSeconds: nil,
      in: containerView
    )
  }

  func handleDownloadSaved(url: URL) {
    let name = url.lastPathComponent
    if let containerView {
      hudToast.show(
        kind: .saved,
        title: "Saved to the Downloads folder",
        subtitle: name,
        revealURL: url,
        autoDismissSeconds: 6.5,
        in: containerView
      )
    }
    guard Bundle.main.bundleURL.pathExtension == "app",
          Bundle.main.bundleIdentifier != nil else { return }
    let content = UNMutableNotificationContent()
    content.title = "File saved"
    content.body = "Saved to Downloads: \(name) (click to reveal in Finder)"
    content.sound = .default
    content.userInfo = ["revealFile": url.path]
    let req = UNNotificationRequest(identifier: "muse-dl-\(nowMs())", content: content, trigger: nil)
    UNUserNotificationCenter.current().add(req, withCompletionHandler: nil)
  }

  func handleDownloadFailed(message: String) {
    if let containerView {
      hudToast.show(
        kind: .error,
        title: "Failed to save file",
        subtitle: message,
        revealURL: nil,
        autoDismissSeconds: 6.0,
        in: containerView
      )
    }
  }

  nonisolated func userNotificationCenter(
    _ center: UNUserNotificationCenter,
    didReceive response: UNNotificationResponse,
    withCompletionHandler completionHandler: @escaping () -> Void
  ) {
    let userInfo = response.notification.request.content.userInfo
    let revealPath = userInfo["revealFile"] as? String
    let accId = userInfo["accountId"] as? String
    Task { @MainActor [weak self] in
      if let revealPath, FileManager.default.fileExists(atPath: revealPath) {
        NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: revealPath)])
        return
      }
      guard let self else { return }
      NSApp.activate(ignoringOtherApps: true)
      self.window?.makeKeyAndOrderFront(nil)
      if let accId, self.store.accounts.contains(where: { $0.id == accId }) {
        _ = try? await self.selectAccount(accId)
      }
    }
    completionHandler()
  }

  @objc private func toggleWindow() {
    if window.isVisible && window.isKeyWindow {
      window.orderOut(nil)
    } else {
      NSApp.activate(ignoringOtherApps: true)
      window.makeKeyAndOrderFront(nil)
    }
  }

  private func setupMainWindow() {
    let rect = NSRect(x: 0, y: 0, width: 1360, height: 880)
    window = NSWindow(
      contentRect: rect,
      styleMask: [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView],
      backing: .buffered,
      defer: false
    )
    window.title = "Muse Switcher"
    window.titleVisibility = .hidden
    window.titlebarAppearsTransparent = true
    window.minSize = NSSize(width: 980, height: 640)
    window.center()
    window.delegate = self

    containerView = NSView(frame: rect)
    containerView.wantsLayer = true
    containerView.autoresizingMask = [.width, .height]
    window.contentView = containerView

    let cfg = WKWebViewConfiguration()
    let ucc = WKUserContentController()
    ucc.addScriptMessageHandler(self, contentWorld: .page, name: "museBridge")
    cfg.userContentController = ucc
    cfg.preferences.setValue(true, forKey: "allowFileAccessFromFileURLs")

    uiWebView = ShellWebView(frame: containerView.bounds, configuration: cfg)
    uiWebView.autoresizingMask = [.width, .height]
    uiWebView.navigationDelegate = self
    uiWebView.uiDelegate = self
    containerView.addSubview(uiWebView)

    if let uiDir = Bundle.main.resourceURL?.appendingPathComponent("ui", isDirectory: true) {
      let indexUrl = uiDir.appendingPathComponent("index.html")
      uiWebView.loadFileURL(indexUrl, allowingReadAccessTo: uiDir)
    }

    window.makeKeyAndOrderFront(nil)
    positionTrafficLights()
    NSApp.activate(ignoringOtherApps: true)

    mouseDownMonitor = NSEvent.addLocalMonitorForEvents(matching: .leftMouseDown) { [weak self] event in
      if event.window == self?.window {
        self?.lastWindowMouseDown = event
      }
      return event
    }
  }

  private func currentStageFrame() -> NSRect {
    guard let bounds = containerView?.bounds else {
      return NSRect(x: SIDEBAR_WIDTH, y: 0, width: 1000, height: 760)
    }
    let leftW: CGFloat = (sidebarCollapsed || miniMode) ? 0 : SIDEBAR_WIDTH
    let topInset: CGFloat = miniMode ? TOP_BAR_HEIGHT : (TOP_BAR_HEIGHT + ACCOUNT_SUBBAR_HEIGHT)
    let w = max(200, bounds.width - leftW)
    let h = max(200, bounds.height - topInset)
    // AppKit origin is bottom-left: y = 0, height = bounds.height - topInset
    return NSRect(x: leftW, y: 0, width: w, height: h)
  }

  func setBackgroundSuspended(_ entry: WarmMuseView, _ suspended: Bool) {
    if !suspended {
      entry.suspendTask?.cancel()
      entry.suspendTask = nil
    }
    guard entry.bgSuspended != suspended else { return }
    entry.bgSuspended = suspended
    let js = "window.__museSetBgSuspended && window.__museSetBgSuspended(\(suspended ? "true" : "false"));"
    entry.webView.evaluateJavaScript(js, completionHandler: nil)
  }

  func isAutoApproveOn(_ accountId: String) -> Bool {
    store.accounts.first(where: { $0.id == accountId })?.autoApproveOn ?? false
  }

  func evictBrokenWarmView(_ accountId: String, view: WarmMuseView) {
    guard warmPool[accountId] === view else { return }
    removeWarmEntry(accountId)
    emitSnapshot()
    // An auto-approve account must not stay unwatched because its
    // background view crashed: bring it back (rotation bounds apply).
    if isAutoApproveOn(accountId) && !isQuitting {
      Task { @MainActor [weak self] in
        try? await Task.sleep(nanoseconds: 1_000_000_000)
        await self?.ensureAutoApproveViews(forceRotate: false)
      }
    }
  }

  func scheduleBackgroundHibernate(for entry: WarmMuseView, delaySeconds: Double) {
    entry.suspendTask?.cancel()
    entry.suspendTask = nil
    // Auto-approve accounts are never hibernated: their page must keep
    // receiving approval cards while the user looks elsewhere.
    guard store.settings.pauseBackgroundConnections, !isAutoApproveOn(entry.accountId) else {
      setBackgroundSuspended(entry, false)
      return
    }
    let accId = entry.accountId
    let delayNs = UInt64(max(0.2, delaySeconds) * 1_000_000_000)
    entry.suspendTask = Task { @MainActor [weak self, weak entry] in
      try? await Task.sleep(nanoseconds: delayNs)
      guard let self, let entry, !Task.isCancelled, !self.isQuitting else { return }
      entry.suspendTask = nil
      guard self.store.settings.pauseBackgroundConnections,
            !self.isAutoApproveOn(accId),
            self.warmPool[accId] === entry,
            !entry.isForeground,
            !self.busyMembers.contains("muse:\(accId)"),
            (self.relayActiveUntilMs[accId] ?? 0) <= nowMs(),
            !self.syncingAccountIds.contains(accId),
            self.accountBotStates[accId] != "working" else { return }
      self.setBackgroundSuspended(entry, true)
    }
  }

  /// Only reloads if a foreground view is genuinely stuck on about:blank or empty after settling (never interrupts active hydration).
  private func verifyForegroundHealth(_ accountId: String, entry: WarmMuseView) {
    Task { @MainActor [weak self, weak entry] in
      try? await Task.sleep(nanoseconds: 4_500_000_000)
      guard let self, let entry, !self.isQuitting,
            self.warmPool[accountId] === entry,
            entry.isForeground,
            !entry.webView.isLoading else { return }
      let urlStr = entry.webView.url?.absoluteString ?? ""
      if urlStr.isEmpty || urlStr == "about:blank" {
        entry.ready = false
        entry.hasPaintedOnce = false
        entry.webView.load(URLRequest(url: URL(string: "https://muse.ai/")!))
        return
      }
      let len = (try? await entry.webView.evaluateJavaScript("(document.body && document.body.innerText || '').trim().length")) as? Int ?? -1
      if len == 0 {
        entry.ready = false
        entry.hasPaintedOnce = false
        entry.webView.load(URLRequest(url: URL(string: "https://muse.ai/")!))
      }
    }
  }

  private var isSplitActive: Bool {
    guard !miniMode,
          let secId = splitSecondaryAccountId,
          secId != activeAccountId,
          store.accounts.contains(where: { $0.id == secId }) else {
      return false
    }
    return true
  }

  func layoutWebViews() {
    guard containerView != nil, uiWebView != nil else { return }
    let showStage = activeSection == "accounts" && !modalOpen && activeAccountId != nil
    let baseFrame = currentStageFrame()
    let splitActive = showStage && isSplitActive

    let leftFrame: NSRect
    let rightFrame: NSRect
    if splitActive {
      let paneH = max(160, baseFrame.height - SPLIT_HEADER_HEIGHT)
      let usableW = max(240, baseFrame.width - SPLIT_DIVIDER_WIDTH)
      let leftW = round(usableW * splitRatio)
      let rightW = max(120, usableW - leftW)
      leftFrame = NSRect(x: baseFrame.minX, y: 0, width: leftW, height: paneH)
      rightFrame = NSRect(x: baseFrame.minX + leftW + SPLIT_DIVIDER_WIDTH, y: 0, width: rightW, height: paneH)
    } else {
      leftFrame = baseFrame
      rightFrame = baseFrame
    }

    for (accId, entry) in warmPool {
      let isPrimary = showStage && accId == activeAccountId
      let isSecondary = splitActive && accId == splitSecondaryAccountId
      let shouldShow = isPrimary || isSecondary
      let targetFrame = isSecondary ? rightFrame : leftFrame
      if entry.webView.frame != targetFrame {
        entry.webView.frame = targetFrame
      }
      let becameForeground = shouldShow && !entry.isForeground
      let becameBackground = !shouldShow && entry.isForeground
      if becameForeground || becameBackground {
        // The watcher may open the Approvals panel only in a view the
        // user is not looking at; keep that flag exact on transitions.
        entry.webView.evaluateJavaScript(
          "window.__museAutoApproveBackground = \(shouldShow ? "false" : "true");",
          completionHandler: nil)
      }
      if shouldShow {
        if entry.webView.isHidden {
          entry.webView.isHidden = false
        }
        if entry.webView.superview == nil || !entry.isForeground {
          containerView.addSubview(entry.webView, positioned: .above, relativeTo: uiWebView)
        }
        entry.isForeground = true
        setBackgroundSuspended(entry, false)
        if becameForeground {
          entry.webView.needsLayout = true
          entry.webView.needsDisplay = true
          if entry.ready {
            entry.webView.evaluateJavaScript(MuseScripts.foregroundResumeReflowJs, completionHandler: nil)
          }
          verifyForegroundHealth(accId, entry: entry)
        }
      } else {
        if entry.webView.superview == nil || entry.isForeground {
          containerView.addSubview(entry.webView, positioned: .below, relativeTo: uiWebView)
        }
        entry.isForeground = false
        let isGroupWorking = busyMembers.contains("muse:\(accId)")
        let isRelayActive = (relayActiveUntilMs[accId] ?? 0) > nowMs()
        let isAutoApprove = isAutoApproveOn(accId)
        // Keep isHidden = false ONLY during initial off-screen paint OR while actively executing a group-chat/relay turn
        // behind uiWebView (so macOS WebKit does not throttle JS timers / React DOM / getBoundingClientRect()!).
        // Auto-approve accounts stay unhidden behind uiWebView for the
        // same reason: a hidden view's timers/DOM can be throttled and
        // the approval card would never surface. Once idle & painted
        // (and not auto-approve), hide it to drop background GPU/CPU
        // usage to ~0% (instant reveal on switch!).
        let shouldHide = entry.hasPaintedOnce && !isGroupWorking && !isRelayActive && !isAutoApprove
        if entry.webView.isHidden != shouldHide {
          entry.webView.isHidden = shouldHide
        }
        if isGroupWorking || isRelayActive || isAutoApprove {
          setBackgroundSuspended(entry, false)
        } else if entry.ready && !entry.bgSuspended && entry.suspendTask == nil && store.settings.pauseBackgroundConnections {
          scheduleBackgroundHibernate(for: entry, delaySeconds: 2.0)
        }
      }
    }
    hudToast.reposition(in: containerView)
  }

  // MARK: - Snapshot & Push to UI

  func makeSnapshot() -> ManagerSnapshot {
    let errs = accountErrors.map { AccountPageError(accountId: $0.key, message: $0.value) }
    let botStates = accountBotStates.map { AccountBotState(accountId: $0.key, status: $0.value) }
    let adapters = mergeSiteAdapters(store.siteAdapterOverrides)
    let ovJson: String
    if store.siteAdapterOverrides.isEmpty {
      ovJson = ""
    } else {
      let enc = JSONEncoder()
      enc.outputFormatting = [.prettyPrinted]
      ovJson = String(data: (try? enc.encode(store.siteAdapterOverrides)) ?? Data(), encoding: .utf8) ?? ""
    }
    let ver = currentAppVersion()
    return ManagerSnapshot(
      platform: "darwin",
      appVersion: ver,
      activeSection: activeSection,
      accounts: store.accounts,
      activeAccountId: activeAccountId,
      warmAccountIds: warmPool.filter { $0.value.ready || $0.key == activeAccountId }.map(\.key),
      accountErrors: errs,
      accountBotStates: botStates,
      syncingAccountIds: Array(syncingAccountIds),
      groupChats: store.groupChats,
      activeGroupId: activeGroupId,
      externalAgents: store.externalAgents,
      skills: store.skills,
      plugins: store.plugins,
      quickPrompts: store.quickPrompts,
      siteAdapters: SiteAdaptersSnapshot(adapters: adapters, hasOverrides: !store.siteAdapterOverrides.isEmpty, overrideJson: ovJson),
      settings: store.settings,
      globalShortcutActive: true,
      globalShortcutError: nil,
      notice: notice,
      userDataDir: userDataDir.path,
      skillsDir: skillsDir.path,
      updateState: updateState,
      downloads: downloadItems,
      relayState: relayState,
      autoApproveLog: store.autoApproveLog
    )
  }

  @discardableResult
  func persistAndEmit() -> ManagerSnapshot {
    StorePersistence.saveAtomic(store, to: storeUrl)
    let snap = makeSnapshot()
    emitSnapshot(snap)
    return snap
  }

  func emitSnapshot(_ snap: ManagerSnapshot? = nil) {
    let s = snap ?? makeSnapshot()
    guard let data = try? JSONEncoder().encode(s),
          let json = String(data: data, encoding: .utf8) else { return }
    let js = "window.__museOnSnapshot && window.__museOnSnapshot(\(json));"
    uiWebView?.evaluateJavaScript(js, completionHandler: nil)
  }

  // MARK: - WKWebView Isolation & Probing

  private func effectiveSameProxyWarmLimit() -> Int {
    if store.settings.isolateSameProxyKeepAlive { return 1 }
    return max(1, min(MAX_WARM_VIEWS, store.settings.sameProxyWarmLimit))
  }

  private func normalizedProxyKey(for account: MuseAccountRecord) -> String {
    (account.proxyUrl ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
  }

  private func normalizedProxyKey(forAccountId accountId: String) -> String {
    guard let acc = store.accounts.first(where: { $0.id == accountId }) else { return "" }
    return normalizedProxyKey(for: acc)
  }

  private func removeWarmEntry(_ accountId: String) {
    if let entry = warmPool.removeValue(forKey: accountId) {
      entry.suspendTask?.cancel()
      entry.suspendTask = nil
      entry.webView.stopLoading()
      entry.webView.removeFromSuperview()
    }
  }

  /// Enforces the per-proxy-group warm cap using LRU eviction (always keeping target, active account, and busy group members).
  private func releaseSameProxyPeers(for target: MuseAccountRecord, reservingNewSlot: Bool = false) {
    let limit = effectiveSameProxyWarmLimit()
    let tp = normalizedProxyKey(for: target)
    let targetPresent = warmPool[target.id] != nil
    let extraSlot = (reservingNewSlot && !targetPresent) ? 1 : 0

    while true {
      let groupIds = warmPool.keys.filter { normalizedProxyKey(forAccountId: $0) == tp }
      if groupIds.count + extraSlot <= limit { break }
      // Auto-approve accounts are evicted last: they must stay watched.
      // They can still be rotated out when every peer is auto-approve
      // (same-network limit), which the 45s rotation then cycles.
      let evictable = groupIds
        .filter { $0 != target.id && $0 != activeAccountId && !busyMembers.contains("muse:\($0)") }
        .compactMap { warmPool[$0] }
        .min(by: { (isAutoApproveOn($0.accountId) ? 1 : 0, $0.lastUsedMs) < (isAutoApproveOn($1.accountId) ? 1 : 0, $1.lastUsedMs) })
      guard let victim = evictable else { break }
      removeWarmEntry(victim.accountId)
    }
  }

  func ensureAccountView(
    _ accountId: String,
    foreground: Bool,
    initialCookies: [CookieSpec]? = nil,
    clearBeforeImport: Bool = false
  ) async throws -> WarmMuseView {
    guard let acc = store.accounts.first(where: { $0.id == accountId }) else { throw AppError("Account not found") }
    if let existing = warmPool[accountId], initialCookies == nil {
      existing.lastUsedMs = nowMs()
      if foreground { releaseSameProxyPeers(for: acc, reservingNewSlot: false) }
      return existing
    }
    removeWarmEntry(accountId)
    releaseSameProxyPeers(for: acc, reservingNewSlot: true)
    if warmPool.count >= MAX_WARM_VIEWS {
      if let oldest = warmPool.values
        .filter({ $0.accountId != accountId && $0.accountId != activeAccountId && $0.accountId != splitSecondaryAccountId && !busyMembers.contains("muse:\($0.accountId)") })
        .min(by: { (isAutoApproveOn($0.accountId) ? 1 : 0, $0.lastUsedMs) < (isAutoApproveOn($1.accountId) ? 1 : 0, $1.lastUsedMs) }) {
        removeWarmEntry(oldest.accountId)
      }
    }
    let entry = WarmMuseView(accountId: accountId, account: acc, frame: currentStageFrame(), controller: self)
    warmPool[accountId] = entry
    entry.webView.isHidden = false
    if foreground {
      entry.isForeground = true
      containerView.addSubview(entry.webView, positioned: .above, relativeTo: uiWebView)
    } else {
      entry.isForeground = false
      containerView.addSubview(entry.webView, positioned: .below, relativeTo: uiWebView)
    }

    if clearBeforeImport {
      await entry.dataStore.removeData(ofTypes: WKWebsiteDataStore.allWebsiteDataTypes(), modifiedSince: .distantPast)
    }
    if let cookies = initialCookies, !cookies.isEmpty {
      for spec in cookies {
        if let hc = makeHTTPCookie(from: spec) {
          await entry.dataStore.httpCookieStore.setCookie(hc)
        }
      }
    }

    entry.webView.load(URLRequest(url: URL(string: "https://muse.ai/")!))
    layoutWebViews()
    return entry
  }

  private func hasSameProxyWarmConflict(for account: MuseAccountRecord) -> Bool {
    let limit = effectiveSameProxyWarmLimit()
    let tp = normalizedProxyKey(for: account)
    var count = warmPool.keys.filter { $0 != account.id && normalizedProxyKey(forAccountId: $0) == tp }.count
    if let activeId = activeAccountId,
       activeId != account.id,
       warmPool[activeId] == nil,
       normalizedProxyKey(forAccountId: activeId) == tp {
      count += 1
    }
    return count >= limit
  }

  /// Gently prewarms authenticated cold accounts into `warmPool` only when background hibernation is disabled
  /// (when `pauseBackgroundConnections` is on, accounts load on-demand to keep RAM footprint low).
  private func prewarmEligibleColdAccounts() async {
    guard !prewarmInflight && !isQuitting else { return }
    guard !store.settings.pauseBackgroundConnections else { return }
    prewarmInflight = true
    defer { prewarmInflight = false }

    // Auto-approve accounts prewarm first: they must be watched even
    // if the user never opens their chat.
    let candidates = store.accounts.enumerated()
      .filter { $0.element.authState != "logged_out" && warmPool[$0.element.id] == nil }
      .sorted(by: { ($0.element.autoApproveOn ? 0 : 1, $0.offset) < ($1.element.autoApproveOn ? 0 : 1, $1.offset) })
      .map { $0.element }
    for acc in candidates {
      if isQuitting || warmPool.count >= MAX_WARM_VIEWS { break }
      if warmPool[acc.id] != nil { continue }
      if hasSameProxyWarmConflict(for: acc) { continue }
      _ = try? await ensureAccountView(acc.id, foreground: false)
      emitSnapshot()
      try? await Task.sleep(nanoseconds: 1_200_000_000)
    }
  }

  /// Keeps every auto-approve (Filtered/Full) account watched without
  /// the user opening its chat: cold ON accounts get a hidden warm
  /// view (behind the UI, never foreground, never navigating the
  /// user's page). Bounds are the existing ones — at most
  /// MAX_WARM_VIEWS (8) warm views total and the user's same-network
  /// prewarm limit — so when more ON accounts exist than fit, they
  /// rotate: each 45s tick (forceRotate) brings the next cold ON
  /// account in, evicting the least-recently-used peer. Within the
  /// bounds every ON account is watched continuously.
  func ensureAutoApproveViews(forceRotate: Bool) async {
    guard !isQuitting else { return }
    let onAccounts = store.accounts.filter { $0.autoApproveOn && $0.authState != "logged_out" }
    guard !onAccounts.isEmpty else { return }
    for acc in onAccounts where warmPool[acc.id] == nil {
      if isQuitting { return }
      let warmOnBefore = Set(onAccounts.map(\.id).filter { warmPool[$0] != nil })
      _ = try? await ensureAccountView(acc.id, foreground: false)
      // If fitting this account rotated another ON account out, stop:
      // the rest are over the bound and take their turn on rotation
      // ticks instead of thrashing every view in one pass.
      let evictedOn = warmOnBefore.contains { warmPool[$0] == nil }
      if evictedOn { break }
      try? await Task.sleep(nanoseconds: 600_000_000)
    }
    if forceRotate, let next = onAccounts.first(where: { warmPool[$0.id] == nil }) {
      _ = try? await ensureAccountView(next.id, foreground: false)
    }
    layoutWebViews()
  }

  /// Evicts idle background WKWebViews to release OS WebContent RAM while keeping cookies/session persisted on disk.
  @discardableResult
  private func reclaimIdleBackgroundViews(forceAll: Bool = false) -> Int {
    if !forceAll && !store.settings.pauseBackgroundConnections { return 0 }
    let now = nowMs()
    let idleThresholdMs: Int64 = forceAll ? 0 : 4 * 60 * 1000
    var toEvict: [String] = []
    for (accId, entry) in warmPool {
      if accId == activeAccountId || accId == splitSecondaryAccountId { continue }
      // Fork: auto-approve (Filtered/Full) accounts are never evicted —
      // their hidden view is the watcher; evicting it would silently
      // stop approvals until the rotation tick re-creates it.
      if isAutoApproveOn(accId) { continue }
      if entry.isForeground { continue }
      if busyMembers.contains("muse:\(accId)") { continue }
      if (relayActiveUntilMs[accId] ?? 0) > now { continue }
      if syncingAccountIds.contains(accId) { continue }
      let bot = accountBotStates[accId] ?? "idle"
      if !forceAll && (bot == "working" || bot == "needs_auth") { continue }
      if forceAll || (now - entry.lastUsedMs >= idleThresholdMs) {
        toEvict.append(accId)
      }
    }
    for id in toEvict {
      removeWarmEntry(id)
    }
    if !toEvict.isEmpty {
      layoutWebViews()
      emitSnapshot()
    }
    return toEvict.count
  }

  func syncPluginsToView(_ entry: WarmMuseView) async {
    let autoPl = store.plugins.first(where: { $0.id == "builtin-auto-approve" })
    // Per-account opt-in only (v1.7.6): the flag follows THIS account.
    // The retired global switch and the plugin toggle enable nothing;
    // the plugin only carries cooldown / extra danger-word config.
    let autoMode = store.accounts.first(where: { $0.id == entry.accountId })?.autoApproveMode ?? "off"
    let autoEnabled = autoMode != "off"
    let cooldownMs = autoPl?.config["cooldownMs"]?.intValue ?? 4000
    let extraDanger = autoPl?.config["extraDangerKeywords"]?.stringValue ?? ""

    let slashPl = store.plugins.first(where: { $0.id == "builtin-quick-skill-palette" })
    let slashEnabled = slashPl?.enabled ?? true
    var slashItems: [PluginSlashCommand] = []
    if slashEnabled {
      for sk in store.skills where sk.enabled && sk.scope != "group_chat" {
        slashItems.append(PluginSlashCommand(command: sk.slug, title: sk.name, description: sk.description, template: sk.content))
      }
      for pl in store.plugins where pl.enabled {
        if let cmds = pl.slashCommands { slashItems.append(contentsOf: cmds) }
      }
    }

    let cssBlocks = store.plugins.filter { $0.enabled && !($0.customCss ?? "").trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }.compactMap(\.customCss).joined(separator: "\n")

    let js = """
    (() => {
      window.__museAutoApprove = \(autoEnabled ? "true" : "false");
      window.__museAutoApproveMode = \(MuseScripts.jsonString(autoMode));
      window.__museAutoApproveBackground = \(entry.isForeground ? "false" : "true");
      window.__museAutoApproveCooldownMs = \(cooldownMs);
      window.__museAutoApproveExtraDanger = \(MuseScripts.jsonString(extraDanger));
      window.__museSlashEnabled = \(slashEnabled ? "true" : "false");
      window.__museSlashItems = \(MuseScripts.jsonString(slashItems));
      let st = document.getElementById('__muse_plugin_css__');
      if (!st) { st = document.createElement('style'); st.id = '__muse_plugin_css__'; (document.head || document.documentElement).appendChild(st); }
      st.textContent = \(MuseScripts.jsonString(cssBlocks));
    })();
    """
    _ = try? await entry.webView.evaluateJavaScript(js)
  }

  func syncPluginsToAllViews() async {
    for entry in warmPool.values { await syncPluginsToView(entry) }
  }

  private func writeCookies(_ cookies: [CookieSpec], toAccountId accountId: String) async -> Int {
    let uuid = UUID(uuidString: accountId) ?? UUID()
    let dataStore = warmPool[accountId]?.dataStore ?? WKWebsiteDataStore(forIdentifier: uuid)
    var count = 0
    for spec in cookies {
      if let hc = makeHTTPCookie(from: spec) {
        await dataStore.httpCookieStore.setCookie(hc)
        count += 1
      }
    }
    return count
  }

  private func readCookies(fromAccountId accountId: String) async -> [CookieSpec] {
    let uuid = UUID(uuidString: accountId) ?? UUID()
    let dataStore = warmPool[accountId]?.dataStore ?? WKWebsiteDataStore(forIdentifier: uuid)
    let all = await dataStore.httpCookieStore.allCookies()
    return all.filter { isMuseAllowedCookieDomain($0.domain) }.map(cookieSpec(from:))
  }

  func isWarmViewCurrent(_ accountId: String, view: WarmMuseView) -> Bool {
    warmPool[accountId] === view
  }

  func isActiveAccount(_ accountId: String) -> Bool {
    activeAccountId == accountId
  }

  func accountMissingQuotaOrEmail(_ accountId: String) -> Bool {
    guard let acc = store.accounts.first(where: { $0.id == accountId }) else { return false }
    return acc.authState != "logged_out" && (acc.quotaDetail == nil || acc.email == nil || acc.avatarUrl == nil)
  }

  private func refreshAllCookieExpiries() async {
    var changed = false
    for idx in store.accounts.indices {
      let accId = store.accounts[idx].id
      if store.accounts[idx].authState == "logged_out" { continue }
      let cookies = await readCookies(fromAccountId: accId)
      if store.accounts[idx].email == nil, let hint = extractEmailHintFromCookies(cookies) {
        store.accounts[idx].email = hint
        if store.accounts[idx].autoAlias || store.accounts[idx].alias.hasPrefix("Account awaiting sign-in") || store.accounts[idx].alias.hasPrefix("Muse Account") {
          store.accounts[idx].alias = hint
        }
        changed = true
      }
      let exp = summarizeCookieExpiry(cookies)
      if store.accounts[idx].cookieExpiresAtMs != exp.expiresAtMs || store.accounts[idx].cookieSessionOnly != exp.sessionOnly {
        store.accounts[idx].cookieExpiresAtMs = exp.expiresAtMs
        store.accounts[idx].cookieSessionOnly = exp.sessionOnly
        changed = true
      }
    }
    if changed { persistAndEmit() }
  }

  func probeAccountView(_ accountId: String, forceQuota: Bool, customWebView: WKWebView? = nil) async {
    guard let targetWv = customWebView ?? warmPool[accountId]?.webView,
          store.accounts.contains(where: { $0.id == accountId }) else { return }

    let warmEntryForWake = (customWebView == nil && forceQuota) ? warmPool[accountId] : nil
    if let warmEntryForWake, warmEntryForWake.bgSuspended {
      setBackgroundSuspended(warmEntryForWake, false)
    }
    defer {
      if let warmEntryForWake, !warmEntryForWake.isForeground, store.settings.pauseBackgroundConnections {
        scheduleBackgroundHibernate(for: warmEntryForWake, delaySeconds: 2.0)
      }
    }

    if forceQuota {
      let triggerJs = """
      (() => {
        try {
          if (typeof window.__museVerifySession === 'function') window.__museVerifySession(true);
          if (typeof window.__museRefreshIdentity === 'function') window.__museRefreshIdentity();
          if (typeof window.__museRefreshBackendQuota === 'function') window.__museRefreshBackendQuota(true);
        } catch (_) {}
      })();
      """
      _ = try? await targetWv.evaluateJavaScript(triggerJs)
      // Wait up to ~3.6s until backend quota settles (handles proxy latency cleanly)
      for _ in 0..<5 {
        try? await Task.sleep(nanoseconds: 720_000_000)
        let ready = (try? await targetWv.evaluateJavaScript("Boolean(window.__museQuotaDetail && !window.__museQuotaInflight)")) as? Bool ?? false
        if ready { break }
      }
    }

    guard let raw = (try? await targetWv.evaluateJavaScript(MuseScripts.identityProbeJs)) as? String,
          let data = raw.data(using: .utf8),
          let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
          let idx = store.accounts.firstIndex(where: { $0.id == accountId }) else { return }

    var changed = false
    var transientChanged = false
    let pageErr = (obj["pageError"] as? String) ?? ""
    let upstreamErr = (obj["upstreamError"] as? String) ?? ""
    if !pageErr.isEmpty {
      if accountErrors[accountId] != pageErr { accountErrors[accountId] = pageErr; transientChanged = true }
    } else if !upstreamErr.isEmpty {
      // The document loaded but its body is a plain-text server/proxy
      // error (e.g. an AsyncSocketException SSL timeout), so didFail
      // never fired. Retry a few times with backoff; the raw error
      // stays visible on the account card either way.
      let now = nowMs()
      let prev = upstreamRetries[accountId] ?? (attempts: 0, lastMs: 0)
      let gapMs: Int64 = prev.attempts == 0 ? 0 : (prev.attempts == 1 ? 8_000 : 20_000)
      var reloadUpstream = false
      if prev.attempts < 3 && now - prev.lastMs >= gapMs {
        upstreamRetries[accountId] = (attempts: prev.attempts + 1, lastMs: now)
        reloadUpstream = true
      }
      let msg = (prev.attempts >= 3 && !reloadUpstream)
        ? "Muse server error; automatic retries did not help. Click refresh to try again: \(upstreamErr)"
        : "Muse server error, retrying automatically: \(upstreamErr)"
      if accountErrors[accountId] != msg { accountErrors[accountId] = msg; transientChanged = true }
      if reloadUpstream { targetWv.reload() }
    } else if accountErrors.removeValue(forKey: accountId) != nil {
      transientChanged = true
    }
    // A page that reached sign-in or the app proves the upstream error
    // cleared; only then reset the retry budget. An empty probe during
    // reload must not reset it, or the retries would loop forever.
    if (obj["auth"] as? Bool) == true || (obj["loggedOut"] as? Bool) == true {
      upstreamRetries.removeValue(forKey: accountId)
    }

    if let typed = obj["typed"] as? String, !typed.isEmpty {
      typedEmailHints[accountId] = typed
    }

    let nextBotStatus = (obj["botStatus"] as? String) ?? "idle"
    if updateBotStatus(accountId, nextStatus: nextBotStatus, allowNotify: customWebView == nil) {
      transientChanged = true
    }

    if (obj["loggedOut"] as? Bool) == true {
      let wasAuth = store.accounts[idx].authState == "authenticated"
      if store.accounts[idx].authState != "logged_out" {
        store.accounts[idx].authState = "logged_out"
        store.accounts[idx].quotaText = nil
        store.accounts[idx].quotaPercent = nil
        store.accounts[idx].quotaDetail = nil
        store.accounts[idx].cookieExpiresAtMs = nil
        store.accounts[idx].cookieSessionOnly = false
        changed = true
      }
      if (obj["staleSession"] as? Bool) == true && wasAuth && customWebView == nil {
        targetWv.load(URLRequest(url: URL(string: "https://muse.ai/api/logout")!))
      }
    } else if (obj["auth"] as? Bool) == true {
      if store.accounts[idx].authState != "authenticated" {
        store.accounts[idx].authState = "authenticated"
        changed = true
      }
      if store.accounts[idx].alias.hasPrefix("Account awaiting sign-in") {
        let fallback = store.accounts[idx].alias.replacingOccurrences(of: "Account awaiting sign-in", with: "Muse Account")
        store.accounts[idx].alias = store.accounts[idx].email ?? typedEmailHints[accountId] ?? store.accounts[idx].displayName ?? fallback
        store.accounts[idx].autoAlias = true
        changed = true
      }
    }

    let emailAuthoritative = (obj["emailAuthoritative"] as? Bool) == true
    let typedEmail = ((obj["auth"] as? Bool) == true) ? typedEmailHints[accountId] : nil
    let detectedEmail = (obj["email"] as? String).flatMap { $0.isEmpty ? nil : $0 } ?? typedEmail
    let isAuthoritative = emailAuthoritative || (typedEmail != nil && detectedEmail == typedEmail)
    if let email = detectedEmail {
      // Never let a non-authoritative scrape from muse.ai overwrite an already-known account email!
      // Only fill when email is missing, OR when the source is truly authoritative (Meta Accounts Center / login form)
      // and the user has not manually locked a custom email in account settings.
      let canUpdate = (store.accounts[idx].email == nil) || (isAuthoritative && !store.accounts[idx].emailLocked)
      if canUpdate && store.accounts[idx].email != email {
        store.accounts[idx].email = email
        if store.accounts[idx].autoAlias || store.accounts[idx].alias.hasPrefix("Account awaiting sign-in") || store.accounts[idx].alias.hasPrefix("Muse Account") {
          store.accounts[idx].alias = email
          store.accounts[idx].autoAlias = true
        }
        changed = true
      }
    }
    if let dn = obj["displayName"] as? String, !dn.isEmpty, store.accounts[idx].displayName != dn {
      store.accounts[idx].displayName = dn
      if (store.accounts[idx].autoAlias || store.accounts[idx].alias.hasPrefix("Account awaiting sign-in")) && store.accounts[idx].email == nil {
        store.accounts[idx].alias = dn
      }
      changed = true
    }
    if let av = obj["avatar"] as? String, !av.isEmpty, store.accounts[idx].avatarUrl != av {
      store.accounts[idx].avatarUrl = av
      changed = true
    }
    if let qdObj = obj["quotaDetail"], !(qdObj is NSNull),
       let qdData = try? JSONSerialization.data(withJSONObject: qdObj),
       let qd = try? JSONDecoder().decode(QuotaDetail.self, from: qdData) {
      if store.accounts[idx].quotaDetail != qd {
        store.accounts[idx].quotaDetail = qd
        store.accounts[idx].quotaText = (obj["quotaText"] as? String) ?? qd.planValue
        store.accounts[idx].quotaPercent = obj["quotaPct"] as? Int
        store.accounts[idx].lastSyncedAtMs = nowMs()
        changed = true
      }
    } else if let qt = obj["quotaText"] as? String, !qt.isEmpty, qt != "正在同步额度…", store.accounts[idx].quotaDetail == nil {
      if store.accounts[idx].quotaText != qt {
        store.accounts[idx].quotaText = qt
        store.accounts[idx].quotaPercent = obj["quotaPct"] as? Int
        changed = true
      }
    }

    let cookies = await readCookies(fromAccountId: accountId)
    if store.accounts[idx].email == nil, let hint = extractEmailHintFromCookies(cookies) {
      store.accounts[idx].email = hint
      if store.accounts[idx].autoAlias || store.accounts[idx].alias.hasPrefix("Account awaiting sign-in") || store.accounts[idx].alias.hasPrefix("Muse Account") {
        store.accounts[idx].alias = hint
      }
      changed = true
    }

    if store.accounts[idx].authState != "logged_out" {
      let exp = summarizeCookieExpiry(cookies)
      if store.accounts[idx].cookieExpiresAtMs != exp.expiresAtMs || store.accounts[idx].cookieSessionOnly != exp.sessionOnly {
        store.accounts[idx].cookieExpiresAtMs = exp.expiresAtMs
        store.accounts[idx].cookieSessionOnly = exp.sessionOnly
        changed = true
      }
    }
    if changed { persistAndEmit() }
    else if transientChanged { emitSnapshot() }

    if store.accounts[idx].authState == "authenticated" && store.accounts[idx].email == nil {
      scheduleSilentMetaEmailProbe(accountId: accountId, cookies: cookies)
    }
  }

  /// Syncs a cold (not in warmPool) Muse account via a short-lived off-screen hidden WKWebView
  /// sharing that account's isolated WKWebsiteDataStore + proxy, so ALL accounts show live quota/email/avatar!
  private func syncColdAccountInBackground(_ accountId: String) async {
    guard warmPool[accountId] == nil,
          let acc = store.accounts.first(where: { $0.id == accountId }),
          acc.authState != "logged_out" else { return }

    syncingAccountIds.insert(accountId)
    emitSnapshot()
    defer {
      syncingAccountIds.remove(accountId)
      emitSnapshot()
    }

    let uuid = UUID(uuidString: accountId) ?? UUID()
    let ds = WKWebsiteDataStore(forIdentifier: uuid)
    if let proxyUrl = acc.proxyUrl, let proxyCfg = makeProxyConfiguration(from: proxyUrl) {
      ds.proxyConfigurations = [proxyCfg]
    } else {
      ds.proxyConfigurations = []
    }
    let cfg = WKWebViewConfiguration()
    cfg.websiteDataStore = ds
    let ucc = WKUserContentController()
    if let tz = acc.timezone, !tz.isEmpty {
      ucc.addUserScript(WKUserScript(source: MuseScripts.timezoneOverrideJs(tz), injectionTime: .atDocumentStart, forMainFrameOnly: false))
    }
    ucc.addUserScript(WKUserScript(source: MuseScripts.runtimeInitJs, injectionTime: .atDocumentStart, forMainFrameOnly: true))
    cfg.userContentController = ucc

    let tempWv = WKWebView(frame: NSRect(x: -2400, y: -2400, width: 1024, height: 768), configuration: cfg)
    tempWv.isHidden = true
    tempWv.customUserAgent = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15"
    containerView.addSubview(tempWv)
    defer {
      tempWv.stopLoading()
      tempWv.removeFromSuperview()
    }

    tempWv.load(URLRequest(url: URL(string: "https://muse.ai/")!))

    // Wait for page hydration & Turbopack quota fetch (up to ~14s max, exits immediately once quotaDetail arrives)
    for attempt in 0..<10 {
      try? await Task.sleep(nanoseconds: attempt == 0 ? 2_200_000_000 : 1_300_000_000)
      if isQuitting || warmPool[accountId] != nil { break }
      let shouldForce = (attempt == 1 || attempt == 4)
      await probeAccountView(accountId, forceQuota: shouldForce, customWebView: tempWv)
      guard let cur = store.accounts.first(where: { $0.id == accountId }) else { break }
      if cur.authState == "logged_out" { break }
      if cur.quotaDetail != nil && cur.avatarUrl != nil { break }
    }
  }

  private func syncMissingColdAccounts() async {
    guard !coldSyncInflight else { return }
    coldSyncInflight = true
    defer { coldSyncInflight = false }

    let targets = store.accounts
      .filter { $0.authState != "logged_out" && warmPool[$0.id] == nil && ($0.quotaDetail == nil || $0.avatarUrl == nil || $0.email == nil) }
      .map(\.id)
    for id in targets {
      if isQuitting { break }
      await syncColdAccountInBackground(id)
      try? await Task.sleep(nanoseconds: 800_000_000)
    }
  }

  private func refreshAllAccounts(includeCold: Bool) async {
    await refreshAllCookieExpiries()
    for id in Array(warmPool.keys) {
      if isQuitting { break }
      syncingAccountIds.insert(id)
      emitSnapshot()
      await probeAccountView(id, forceQuota: true)
      syncingAccountIds.remove(id)
      emitSnapshot()
      try? await Task.sleep(nanoseconds: 600_000_000)
    }
    if includeCold && !coldSyncInflight {
      coldSyncInflight = true
      defer { coldSyncInflight = false }
      let coldAccounts = store.accounts.filter { $0.authState != "logged_out" && warmPool[$0.id] == nil }
      for acc in coldAccounts {
        if isQuitting { break }
        if !hasSameProxyWarmConflict(for: acc) && warmPool.count < MAX_WARM_VIEWS {
          syncingAccountIds.insert(acc.id)
          emitSnapshot()
          _ = try? await ensureAccountView(acc.id, foreground: false)
          try? await Task.sleep(nanoseconds: 2_200_000_000)
          if !isQuitting {
            await probeAccountView(acc.id, forceQuota: true)
          }
          syncingAccountIds.remove(acc.id)
          emitSnapshot()
        } else {
          await syncColdAccountInBackground(acc.id)
        }
        try? await Task.sleep(nanoseconds: 600_000_000)
      }
    }
  }

  private func scheduleSilentMetaEmailProbe(accountId: String, cookies: [CookieSpec]) {
    guard !metaEmailProbeInflight.contains(accountId) else { return }
    let now = nowMs()
    if let prev = metaEmailProbedAtMs[accountId], now - prev < 180_000 { return }
    let hasMetaCookies = cookies.contains { hostMatchesDomain($0.domain, "meta.com") }
    guard hasMetaCookies else { return }
    guard let acc = store.accounts.first(where: { $0.id == accountId }) else { return }

    metaEmailProbeInflight.insert(accountId)
    metaEmailProbedAtMs[accountId] = now

    Task { @MainActor [weak self] in
      guard let self else { return }
      defer { self.metaEmailProbeInflight.remove(accountId) }

      let uuid = UUID(uuidString: accountId) ?? UUID()
      let ds = self.warmPool[accountId]?.dataStore ?? WKWebsiteDataStore(forIdentifier: uuid)
      if let proxyUrl = acc.proxyUrl, let proxyCfg = makeProxyConfiguration(from: proxyUrl) {
        ds.proxyConfigurations = [proxyCfg]
      }
      let cfg = WKWebViewConfiguration()
      cfg.websiteDataStore = ds
      let tempWv = WKWebView(frame: NSRect(x: -2000, y: -2000, width: 800, height: 600), configuration: cfg)
      tempWv.isHidden = true
      tempWv.customUserAgent = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15"
      self.containerView.addSubview(tempWv)
      defer {
        tempWv.stopLoading()
        tempWv.removeFromSuperview()
      }

      tempWv.load(URLRequest(url: URL(string: "https://accountscenter.meta.com/")!))

      for attempt in 0..<15 {
        try? await Task.sleep(nanoseconds: attempt == 0 ? 1_000_000_000 : 700_000_000)
        guard let curIdx = self.store.accounts.firstIndex(where: { $0.id == accountId }),
              self.store.accounts[curIdx].email == nil else { break }
        guard let raw = (try? await tempWv.evaluateJavaScript(MuseScripts.identityProbeJs)) as? String,
              let data = raw.data(using: .utf8),
              let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { continue }
        if (obj["loggedOut"] as? Bool) == true { break }
        if let email = obj["email"] as? String, !email.isEmpty {
          self.store.accounts[curIdx].email = email
          if self.store.accounts[curIdx].autoAlias || self.store.accounts[curIdx].alias.hasPrefix("Account awaiting sign-in") || self.store.accounts[curIdx].alias.hasPrefix("Muse Account") {
            self.store.accounts[curIdx].alias = email
            self.store.accounts[curIdx].autoAlias = true
          }
          self.persistAndEmit()
          break
        }
      }
    }
  }

  private func updateBotStatus(_ accountId: String, nextStatus: String, allowNotify: Bool) -> Bool {
    let prev = accountBotStates[accountId] ?? "idle"
    guard prev != nextStatus else { return false }
    accountBotStates[accountId] = nextStatus
    updateTrayTooltip()
    if allowNotify {
      let isBackgroundOrHidden = (accountId != activeAccountId) || !NSApp.isActive || !(window?.isVisible ?? true)
      if isBackgroundOrHidden, let alias = store.accounts.first(where: { $0.id == accountId })?.alias {
        if prev == "working" && nextStatus == "idle" {
          postDesktopNotification(title: "Muse task completed", body: "\"\(alias)\" has finished replying. Click to view", accountId: accountId)
        } else if nextStatus == "needs_auth" {
          postDesktopNotification(title: "Muse awaiting confirmation / approval", body: "\"\(alias)\" is waiting for confirmation. Click to handle it", accountId: accountId)
        }
      }
    }
    return true
  }

  private func updateTrayTooltip() {
    let pendingCount = accountBotStates.values.filter { $0 == "needs_auth" }.count
    if pendingCount > 0 {
      let suffix = uiText(
        en: "account(s) awaiting confirmation",
        id: "akun menunggu konfirmasi",
        zh: "个账号等待确认"
      )
      statusItem?.button?.toolTip = "Muse Switcher · \(pendingCount) \(suffix)"
    } else {
      statusItem?.button?.toolTip = "Muse Switcher"
    }
  }

  /// Drains the page-side auto-approve click queue into the audit log.
  /// Entries carry time + button label only; the account is added here.
  private func drainAutoApproveLog(_ accountId: String) async {
    guard let entry = warmPool[accountId], entry.ready else { return }
    guard isAutoApproveOn(accountId) else { return }
    let js = "JSON.stringify((typeof window.__museAutoApproveDrainLog === 'function') ? window.__museAutoApproveDrainLog() : [])"
    guard let raw = (try? await entry.webView.evaluateJavaScript(js)) as? String,
          let data = raw.data(using: .utf8),
          let items = (try? JSONSerialization.jsonObject(with: data)) as? [[String: Any]],
          !items.isEmpty else { return }
    let alias = store.accounts.first(where: { $0.id == accountId })?.alias ?? accountId
    for item in items {
      let at = (item["at"] as? NSNumber)?.int64Value ?? nowMs()
      let label = String(((item["label"] as? String) ?? "Allow").prefix(32))
      let mode = (item["mode"] as? String).flatMap { ($0 == "filtered" || $0 == "full") ? $0 : nil }
      store.autoApproveLog.append(AutoApproveLogEntry(
        id: UUID().uuidString.lowercased(), accountId: accountId, alias: alias, atMs: at, label: label, mode: mode))
    }
    if store.autoApproveLog.count > 100 {
      store.autoApproveLog.removeFirst(store.autoApproveLog.count - 100)
    }
    persistAndEmit()
  }

  private func probeBackgroundBotStatus(_ accountId: String) async {
    guard let entry = warmPool[accountId], entry.ready else { return }
    guard let st = (try? await entry.webView.evaluateJavaScript(MuseScripts.lightBotStatusProbeJs)) as? String else { return }
    if updateBotStatus(accountId, nextStatus: st, allowNotify: true) {
      emitSnapshot()
    }
  }

  private func startTimers() {
    probeTimer?.invalidate()
    probeTimer = Timer.scheduledTimer(withTimeInterval: 5.0, repeats: true) { [weak self] _ in
      Task { @MainActor in
        guard let self else { return }
        if let id = self.activeAccountId, self.warmPool[id] != nil {
          await self.probeAccountView(id, forceQuota: false)
        }
        // Lightweight (<1ms, zero network) check on ALL ready background warm views so pending approvals are NEVER missed!
        for (bgId, entry) in self.warmPool where bgId != self.activeAccountId && entry.ready {
          await self.probeBackgroundBotStatus(bgId)
        }
        // Drive the auto-approve scan natively every tick as well as
        // from the page interval, so a throttled background timer can
        // never leave a pending card unclicked. Background views may
        // open the Approvals panel; the visible page never does.
        for (accId, entry) in self.warmPool where entry.ready && self.isAutoApproveOn(accId) {
          let js = "window.__museAutoApproveBackground = \(entry.isForeground ? "false" : "true"); window.__museScanAutoApprove && window.__museScanAutoApprove();"
          _ = try? await entry.webView.evaluateJavaScript(js)
        }
        for id in Array(self.warmPool.keys) {
          await self.drainAutoApproveLog(id)
        }
        // Rotate over-bound auto-approve accounts in every ~45s.
        self.probeTickCount += 1
        if self.probeTickCount % 9 == 0 {
          await self.ensureAutoApproveViews(forceRotate: true)
        }
        self.reclaimIdleBackgroundViews(forceAll: false)
      }
    }
    restartSilentSyncTimer()
    restartUpdateCheckTimer()
  }

  private func restartUpdateCheckTimer() {
    updateCheckTimer?.invalidate()
    updateCheckTimer = nil
    guard store.settings.autoCheckUpdates else { return }
    // Poll silently every 30 minutes so long-running sessions notice new releases within half an hour
    updateCheckTimer = Timer.scheduledTimer(withTimeInterval: 1800.0, repeats: true) { [weak self] _ in
      Task { @MainActor [weak self] in
        guard let self, !self.isQuitting, self.store.settings.autoCheckUpdates else { return }
        await self.performUpdateCheck(silent: true)
      }
    }
  }

  /// Picks the authenticated Muse account with the most remaining quota (base quota preferred, extra quota fallback).
  private func bestQuotaAccount(excluding excludedId: String?) -> MuseAccountRecord? {
    let candidates = store.accounts.filter { acc in
      acc.id != excludedId && acc.authState != "logged_out" && accountErrors[acc.id] == nil
    }
    guard !candidates.isEmpty else { return nil }
    func score(_ acc: MuseAccountRecord) -> (Int, Int, Int) {
      // Lower tuple is better: (tier: 0=base available, 1=extra fallback, 2=unknown/depleted, pct, extraPct)
      if let d = acc.quotaDetail {
        if d.planValue.contains("无限") { return (0, 0, 0) }
        if let p = d.planUsedPercent {
          if p < 100 { return (0, p, d.extraUsedPercent ?? 50) }
          if let e = d.extraUsedPercent, e < 100 { return (1, e, 100) }
          return (2, 100, 100)
        }
        return (0, 45, 50)
      }
      if let pct = acc.quotaPercent {
        // quotaPercent is remaining%
        let used = max(0, min(100, 100 - pct))
        return (used < 100 ? 0 : 2, used, 50)
      }
      return (1, 50, 50)
    }
    return candidates.min { a, b in score(a) < score(b) }
  }

  private func normalizeTags(_ raw: Any?) -> [String] {
    var list: [String] = []
    if let arr = raw as? [String] {
      list = arr
    } else if let str = raw as? String {
      list = str.components(separatedBy: CharacterSet(charactersIn: ",，、;；"))
    }
    var out: [String] = []
    var seen: Set<String> = []
    for item in list {
      let clean = String(item.trimmingCharacters(in: .whitespacesAndNewlines).prefix(16))
      if !clean.isEmpty && !seen.contains(clean.lowercased()) {
        seen.insert(clean.lowercased())
        out.append(clean)
        if out.count >= 6 { break }
      }
    }
    return out
  }

  private func restartSilentSyncTimer() {
    silentSyncTimer?.invalidate()
    silentSyncTimer = nil
    let mins = store.settings.silentSyncIntervalMins
    let keepPl = store.plugins.first(where: { $0.id == "builtin-quota-keepalive" })
    guard mins > 0 && (keepPl?.enabled ?? true) else { return }
    silentSyncTimer = Timer.scheduledTimer(withTimeInterval: TimeInterval(mins * 60), repeats: true) { [weak self] _ in
      Task { @MainActor in
        guard let self else { return }
        await self.refreshAllAccounts(includeCold: true)
      }
    }
  }

  // MARK: - Account Operations

  func selectAccount(_ accountId: String) async throws -> ManagerSnapshot {
    guard let acc = store.accounts.first(where: { $0.id == accountId }) else { throw AppError("Account not found") }
    let prevActive = activeAccountId
    if splitSecondaryAccountId == accountId {
      splitSecondaryAccountId = (prevActive != nil && prevActive != accountId) ? prevActive : nil
    }
    activeAccountId = accountId
    store.lastActiveAccountId = accountId
    activeSection = "accounts"
    notice = nil

    // Instant warm-hit path: flip visibility & resume media synchronously (<50ms, zero page reload!)
    if let existing = warmPool[accountId] {
      existing.lastUsedMs = nowMs()
      releaseSameProxyPeers(for: acc)
      layoutWebViews()
      let snap = makeSnapshot()
      emitSnapshot(snap)
      StorePersistence.saveAtomic(store, to: storeUrl)
      Task { @MainActor [weak self] in
        guard let self, !self.isQuitting else { return }
        await self.probeAccountView(accountId, forceQuota: false)
      }
      return snap
    }

    // Cold miss path: spin up account view and immediately update UI, then gently prewarm peers in background
    _ = try await ensureAccountView(accountId, foreground: true)
    layoutWebViews()
    let snap = persistAndEmit()
    Task { @MainActor [weak self] in
      try? await Task.sleep(nanoseconds: 1_500_000_000)
      guard let self, !self.isQuitting else { return }
      await self.prewarmEligibleColdAccounts()
    }
    return snap
  }

  // MARK: - Bridge Router (WKScriptMessageHandlerWithReply)

  func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) async -> (Any?, String?) {
    guard let body = message.body as? [String: Any],
          let method = body["method"] as? String else {
      return (nil, "Invalid bridge request")
    }
    let args = (body["args"] as? [Any]) ?? []
    do {
      let result = try await dispatch(method: method, args: args)
      return (result, nil)
    } catch {
      return (nil, error.localizedDescription)
    }
  }

  private func toJsonObj<T: Encodable>(_ value: T) throws -> Any {
    let data = try JSONEncoder().encode(value)
    return try JSONSerialization.jsonObject(with: data)
  }

  private func decodeArg<T: Decodable>(_ raw: Any?, as type: T.Type) throws -> T {
    guard let raw, !(raw is NSNull) else { throw AppError("Missing required parameter") }
    let data = try JSONSerialization.data(withJSONObject: raw)
    return try JSONDecoder().decode(type, from: data)
  }

  private func dispatch(method: String, args: [Any]) async throws -> Any {
    switch method {
    case "getSnapshot":
      return try toJsonObj(makeSnapshot())

    case "setSection":
      activeSection = (args.first as? String) ?? "accounts"
      notice = nil
      layoutWebViews()
      let snap = makeSnapshot()
      emitSnapshot(snap)
      return try toJsonObj(snap)

    case "setModalOpen":
      modalOpen = (args.first as? Bool) ?? false
      layoutWebViews()
      return true

    case "setUiLanguage":
      let raw = (args.first as? String) ?? "en-US"
      let lang = ["zh-CN", "en-US", "id-ID"].contains(raw) ? raw : "en-US"
      store.settings.uiLanguage = lang
      applyUiLanguage(lang)
      return try toJsonObj(persistAndEmit())

    case "setSidebarCollapsed":
      sidebarCollapsed = (args.first as? Bool) ?? false
      layoutWebViews()
      return true

    case "startWindowDrag":
      let ev = lastWindowMouseDown ?? uiWebView.lastMouseDownEvent ?? NSApp.currentEvent
      if let ev, (NSEvent.pressedMouseButtons & 1) != 0 {
        DispatchQueue.main.async { [weak self] in
          guard let self, (NSEvent.pressedMouseButtons & 1) != 0 else { return }
          self.window.performDrag(with: ev)
        }
      }
      return true

    case "toggleWindowZoom":
      window.performZoom(nil)
      return true

    case "setMiniMode":
      let next = (args.first as? Bool) ?? !miniMode
      if next != miniMode {
        miniMode = next
        if miniMode {
          preMiniFrame = window.frame
          window.minSize = NSSize(width: 360, height: 500)
          window.level = .floating
          let screenFrame = window.screen?.visibleFrame ?? NSScreen.main?.visibleFrame ?? NSRect(x: 0, y: 0, width: 1440, height: 900)
          let w: CGFloat = 420
          let h: CGFloat = min(680, screenFrame.height - 40)
          let x = screenFrame.maxX - w - 20
          let y = screenFrame.maxY - h - 20
          window.setFrame(NSRect(x: x, y: y, width: w, height: h), display: true, animate: true)
        } else {
          window.level = .normal
          window.minSize = NSSize(width: 980, height: 640)
          if let saved = preMiniFrame {
            window.setFrame(saved, display: true, animate: true)
          }
        }
        positionTrafficLights()
        layoutWebViews()
      }
      return ["mini": miniMode]

    case "setSplitView":
      let rawId = ((args.first as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      let rawRatio = (args.count > 1 ? (args[1] as? NSNumber)?.doubleValue : nil) ?? -1
      if rawRatio > 0 {
        splitRatio = CGFloat(max(0.28, min(0.72, rawRatio)))
      }
      if rawId.isEmpty {
        splitSecondaryAccountId = nil
      } else if store.accounts.contains(where: { $0.id == rawId }), rawId != activeAccountId {
        splitSecondaryAccountId = rawId
        _ = try? await ensureAccountView(rawId, foreground: true)
      }
      layoutWebViews()
      return [
        "secondaryAccountId": splitSecondaryAccountId as Any,
        "ratio": Double(splitRatio),
      ]

    case "setActiveMuseZoom":
      let delta = (args.first as? NSNumber)?.doubleValue ?? 0
      guard let id = activeAccountId, let entry = warmPool[id] else {
        return ["zoomPercent": 100]
      }
      let nextZoom: CGFloat = delta == 0 ? 1.0 : max(0.6, min(1.8, entry.webView.pageZoom + CGFloat(delta)))
      entry.webView.pageZoom = nextZoom
      return ["zoomPercent": Int(round(nextZoom * 100))]

    case "freeBackgroundMemory":
      let freed = reclaimIdleBackgroundViews(forceAll: true)
      return ["freed": freed, "warmCount": warmPool.count]

    case "scanScheduledTasks":
      var results: [[String: Any]] = []
      for acc in store.accounts {
        guard let entry = warmPool[acc.id], entry.ready else { continue }
        let raw = (try? await entry.webView.evaluateJavaScript(MuseScripts.scanScheduledTasksJs)) as? String ?? "{}"
        guard let obj = try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any],
              let list = obj["tasks"] as? [[String: Any]] else { continue }
        for (idx, item) in list.enumerated() {
          results.append([
            "id": "\(acc.id)_\(idx)",
            "accountId": acc.id,
            "accountAlias": acc.alias,
            "title": (item["title"] as? String) ?? "",
            "schedule": (item["schedule"] as? String) ?? "",
            "status": (item["status"] as? String) ?? "",
          ])
        }
      }
      return results

    case "createAccount":
      let p = (args.first as? [String: Any]) ?? [:]
      let proxy = try normalizeAccountProxy(p["proxyUrl"] as? String)
      let tz = ((p["timezone"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      let cookieText = ((p["cookieText"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      let cookies = cookieText.isEmpty ? [] : try parseCookieInput(cookieText)
      let emailHint = cookies.isEmpty ? nil : extractEmailHintFromCookies(cookies)
      let id = UUID().uuidString.lowercased()
      let rawAlias = ((p["alias"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      let autoAlias = rawAlias.isEmpty
      let alias = !rawAlias.isEmpty ? rawAlias : (emailHint ?? (cookies.isEmpty ? "Account awaiting sign-in \(store.accounts.count + 1)" : "Muse Account \(store.accounts.count + 1)"))
      let exp = cookies.isEmpty ? CookieExpirySummary(expiresAtMs: nil, sessionOnly: false) : summarizeCookieExpiry(cookies)
      let tags = normalizeTags(p["tags"])
      let pinned = (p["pinned"] as? Bool) ?? false
      let autoApprove = (p["autoApprove"] as? Bool) ?? false
      let autoApproveMode = (p["autoApproveMode"] as? String) ?? (autoApprove ? "filtered" : "off")
      let rec = MuseAccountRecord(
        id: id, alias: alias, email: emailHint, displayName: nil,
        note: String(((p["note"] as? String) ?? "").prefix(120)),
        createdAtMs: nowMs(), autoAlias: autoAlias, proxyUrl: proxy,
        timezone: tz.isEmpty ? nil : tz, avatarUrl: nil, quotaText: nil, quotaPercent: nil, quotaDetail: nil,
        authState: cookies.isEmpty ? "unknown" : "authenticated",
        cookieExpiresAtMs: exp.expiresAtMs, cookieSessionOnly: exp.sessionOnly, lastSyncedAtMs: nil,
        pinned: pinned, tags: tags, autoApprove: autoApprove, autoApproveMode: autoApproveMode
      )
      store.accounts.append(rec)
      activeAccountId = id
      store.lastActiveAccountId = id
      activeSection = "accounts"
      notice = cookies.isEmpty ? "Created \"\(alias)\". Please sign in on the right." : "Created \"\(alias)\" and imported \(cookies.count) cookies"
      let snap = persistAndEmit()
      _ = try await ensureAccountView(id, foreground: true, initialCookies: cookies.isEmpty ? nil : cookies, clearBeforeImport: false)
      if !cookies.isEmpty && emailHint == nil {
        scheduleSilentMetaEmailProbe(accountId: id, cookies: cookies)
      }
      layoutWebViews()
      return try toJsonObj(snap)

    case "selectAccount":
      guard let id = args.first as? String else { throw AppError("Missing account ID") }
      return try toJsonObj(try await selectAccount(id))

    case "updateAccount":
      let p = (args.first as? [String: Any]) ?? [:]
      guard let id = p["accountId"] as? String,
            let idx = store.accounts.firstIndex(where: { $0.id == id }) else { throw AppError("Account not found") }
      var needsRecreate = false
      if let a = (p["alias"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines), !a.isEmpty {
        let nextAlias = String(a.prefix(48))
        if nextAlias != store.accounts[idx].alias && !nextAlias.hasPrefix("Account awaiting sign-in") {
          store.accounts[idx].alias = nextAlias
          store.accounts[idx].autoAlias = false
        }
      }
      if let n = p["note"] as? String { store.accounts[idx].note = String(n.prefix(120)) }
      if p.keys.contains("email") {
        let rawEmail = ((p["email"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if rawEmail.isEmpty {
          store.accounts[idx].email = nil
          store.accounts[idx].emailLocked = false
          metaEmailProbedAtMs.removeValue(forKey: id)
        } else if rawEmail != store.accounts[idx].email {
          store.accounts[idx].email = String(rawEmail.prefix(120))
          store.accounts[idx].emailLocked = true
        }
      }
      if p.keys.contains("tags") { store.accounts[idx].tags = normalizeTags(p["tags"]) }
      if let pin = p["pinned"] as? Bool { store.accounts[idx].pinned = pin }
      if let mode = p["autoApproveMode"] as? String {
        store.accounts[idx].setAutoApproveMode(mode)
      } else if let aa = p["autoApprove"] as? Bool {
        if !aa { store.accounts[idx].setAutoApproveMode("off") }
        else if !store.accounts[idx].autoApproveOn { store.accounts[idx].setAutoApproveMode("filtered") }
      }
      if p.keys.contains("proxyUrl") {
        let np = try normalizeAccountProxy(p["proxyUrl"] as? String)
        if store.accounts[idx].proxyUrl != np { store.accounts[idx].proxyUrl = np; needsRecreate = true }
      }
      if p.keys.contains("timezone") {
        let ntz = ((p["timezone"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        let cleanTz = ntz.isEmpty ? nil : ntz
        if store.accounts[idx].timezone != cleanTz { store.accounts[idx].timezone = cleanTz; needsRecreate = true }
      }
      var importedCookies: [CookieSpec]? = nil
      if let ck = (p["cookieText"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines), !ck.isEmpty {
        let parsed = try parseCookieInput(ck)
        importedCookies = parsed
        let eh = extractEmailHintFromCookies(parsed)
        store.accounts[idx].email = eh
        store.accounts[idx].displayName = nil
        store.accounts[idx].avatarUrl = nil
        store.accounts[idx].quotaText = nil
        store.accounts[idx].quotaPercent = nil
        store.accounts[idx].quotaDetail = nil
        if store.accounts[idx].autoAlias || store.accounts[idx].alias.hasPrefix("Account awaiting sign-in") {
          let fallback = store.accounts[idx].alias.replacingOccurrences(of: "Account awaiting sign-in", with: "Muse Account")
          store.accounts[idx].alias = eh ?? fallback
          store.accounts[idx].autoAlias = true
        }
        let exp = summarizeCookieExpiry(parsed)
        store.accounts[idx].cookieExpiresAtMs = exp.expiresAtMs
        store.accounts[idx].cookieSessionOnly = exp.sessionOnly
        store.accounts[idx].authState = "authenticated"
        store.accounts[idx].setAutoApproveMode("off")
        accountErrors.removeValue(forKey: id)
        notice = "Cleared the old session and imported \(parsed.count) cookies for \"\(store.accounts[idx].alias)\""
        needsRecreate = true
      }
      if let importedCookies {
        metaEmailProbedAtMs.removeValue(forKey: id)
        _ = try await ensureAccountView(id, foreground: activeAccountId == id, initialCookies: importedCookies, clearBeforeImport: true)
        if store.accounts[idx].email == nil {
          scheduleSilentMetaEmailProbe(accountId: id, cookies: importedCookies)
        }
      } else if needsRecreate, let old = warmPool.removeValue(forKey: id) {
        old.webView.removeFromSuperview()
        if activeAccountId == id || splitSecondaryAccountId == id {
          _ = try await ensureAccountView(id, foreground: true)
        } else if store.accounts[idx].autoApproveOn {
          _ = try? await ensureAccountView(id, foreground: false)
        }
      }
      // Turning auto-approve on starts watching immediately, even if
      // this account's chat has never been opened.
      if isAutoApproveOn(id) && warmPool[id] == nil {
        await ensureAutoApproveViews(forceRotate: false)
      }
      if let entry = warmPool[id] { await syncPluginsToView(entry) }
      layoutWebViews()
      return try toJsonObj(persistAndEmit())

    case "deleteAccount":
      guard let id = args.first as? String,
            let idx = store.accounts.firstIndex(where: { $0.id == id }) else { throw AppError("Account not found") }
      let removed = store.accounts.remove(at: idx)
      if let entry = warmPool.removeValue(forKey: id) { entry.webView.removeFromSuperview() }
      if let mv = mobileMirrorPool.removeValue(forKey: id) { mv.webView.stopLoading(); mv.webView.removeFromSuperview() }
      if let uuid = UUID(uuidString: id) {
        try? await WKWebsiteDataStore.remove(forIdentifier: uuid)
      }
      accountErrors.removeValue(forKey: id)
      let key = MemberKey(kind: "muse", id: id)
      for i in store.groupChats.indices {
        store.groupChats[i].members.removeAll { $0 == key }
        store.groupChats[i].memberRoles.removeAll { $0.member == key }
        store.groupChats[i].threadBindings.removeAll { $0.member == key }
        store.groupChats[i].memberProfiles.removeAll { $0.member == key }
        if store.groupChats[i].orchestrator == key {
          store.groupChats[i].orchestrator =
            store.groupChats[i].members.first(where: { $0.kind == "muse" })
        }
      }
      if splitSecondaryAccountId == id {
        splitSecondaryAccountId = nil
      }
      if activeAccountId == id {
        activeAccountId = store.accounts.first?.id
        store.lastActiveAccountId = activeAccountId
        if let nextId = activeAccountId { _ = try? await ensureAccountView(nextId, foreground: true) }
      }
      notice = "Deleted account \"\(removed.alias)\""
      layoutWebViews()
      return try toJsonObj(persistAndEmit())

    case "clearAccountSession":
      guard let id = args.first as? String,
            let idx = store.accounts.firstIndex(where: { $0.id == id }) else { throw AppError("Account not found") }
      let uuid = UUID(uuidString: id) ?? UUID()
      let ds = warmPool[id]?.dataStore ?? WKWebsiteDataStore(forIdentifier: uuid)
      await ds.removeData(ofTypes: WKWebsiteDataStore.allWebsiteDataTypes(), modifiedSince: .distantPast)
      store.accounts[idx].authState = "logged_out"
      store.accounts[idx].setAutoApproveMode("off")
      store.accounts[idx].email = nil
      store.accounts[idx].emailLocked = false
      store.accounts[idx].displayName = nil
      store.accounts[idx].avatarUrl = nil
      store.accounts[idx].quotaText = nil
      store.accounts[idx].quotaPercent = nil
      store.accounts[idx].quotaDetail = nil
      store.accounts[idx].cookieExpiresAtMs = nil
      store.accounts[idx].cookieSessionOnly = false
      accountErrors.removeValue(forKey: id)
      if let entry = warmPool[id] { await syncPluginsToView(entry) }
      warmPool[id]?.webView.load(URLRequest(url: URL(string: "https://muse.ai/")!))
      if let mv = mobileMirrorPool.removeValue(forKey: id) { mv.webView.stopLoading(); mv.webView.removeFromSuperview() }
      notice = "Cleared session data for \"\(store.accounts[idx].alias)\". Please sign in again"
      return try toJsonObj(persistAndEmit())

    case "reorderAccounts":
      let orderedIds = (args.first as? [String]) ?? []
      guard !orderedIds.isEmpty else { return try toJsonObj(makeSnapshot()) }
      var byId: [String: MuseAccountRecord] = [:]
      for acc in store.accounts { byId[acc.id] = acc }
      var next: [MuseAccountRecord] = []
      var seen: Set<String> = []
      for id in orderedIds {
        if let acc = byId[id], !seen.contains(id) {
          next.append(acc)
          seen.insert(id)
        }
      }
      for acc in store.accounts where !seen.contains(acc.id) {
        next.append(acc)
      }
      store.accounts = next
      return try toJsonObj(persistAndEmit())

    case "refreshAccountQuota":
      if let id = args.first as? String, !id.isEmpty {
        syncingAccountIds.insert(id)
        emitSnapshot()
        _ = try await ensureAccountView(id, foreground: id == activeAccountId)
        await probeAccountView(id, forceQuota: true)
        syncingAccountIds.remove(id)
        notice = "Synced the current account's quota, avatar, and status"
        return try toJsonObj(persistAndEmit())
      } else {
        notice = "Syncing quota, email, and status for all accounts…"
        let snap = makeSnapshot()
        emitSnapshot(snap)
        Task { @MainActor [weak self] in
          guard let self else { return }
          await self.refreshAllAccounts(includeCold: true)
          self.notice = "Finished syncing quota and status for all \(self.store.accounts.count) accounts"
          self.persistAndEmit()
        }
        return try toJsonObj(snap)
      }

    case "copyAccountCookies":
      guard let id = args.first as? String else { throw AppError("Missing account ID") }
      let fmt = (args.count > 1 ? args[1] as? String : nil) ?? "netscape"
      let cookies = await readCookies(fromAccountId: id)
      guard !cookies.isEmpty else { throw AppError("No Muse/Meta cookies in this account's isolated container") }
      let text: String
      if fmt == "json" {
        let enc = JSONEncoder(); enc.outputFormatting = [.prettyPrinted]
        text = String(data: try enc.encode(cookies), encoding: .utf8) ?? "[]"
      } else if fmt == "header" {
        text = formatCookiesAsHeader(cookies)
      } else {
        text = formatCookiesAsNetscape(cookies)
      }
      NSPasteboard.general.clearContents()
      NSPasteboard.general.setString(text, forType: .string)
      notice = "Copied \(cookies.count) cookies (\(fmt.uppercased()))"
      emitSnapshot()
      return ["count": cookies.count, "format": fmt]

    case "testProxy":
      let res = try await testAccountProxy(args.first as? String)
      return try toJsonObj(res)

    case "togglePinAccount":
      guard let id = args.first as? String,
            let idx = store.accounts.firstIndex(where: { $0.id == id }) else { throw AppError("Account not found") }
      store.accounts[idx].pinned.toggle()
      notice = store.accounts[idx].pinned ? "Pinned account \"\(store.accounts[idx].alias)\"" : "Unpinned \"\(store.accounts[idx].alias)\""
      return try toJsonObj(persistAndEmit())

    case "reloadActiveMuse":
      if let id = activeAccountId { warmPool[id]?.webView.reload() }
      return true

    case "navigateActiveMuse":
      let action = (args.first as? String) ?? "home"
      guard let id = activeAccountId, let wv = warmPool[id]?.webView else { return false }
      if action == "back" {
        if wv.canGoBack { wv.goBack() }
      } else if action == "forward" {
        if wv.canGoForward { wv.goForward() }
      } else {
        wv.load(URLRequest(url: URL(string: "https://muse.ai/")!))
      }
      return true

    case "copyActiveMuseUrl":
      guard let id = activeAccountId, let wv = warmPool[id]?.webView else { throw AppError("Select a Muse account first") }
      let url = wv.url?.absoluteString ?? "https://muse.ai/"
      NSPasteboard.general.clearContents()
      NSPasteboard.general.setString(url, forType: .string)
      notice = "Copied the current Muse page link"
      emitSnapshot()
      return ["url": url]

    case "switchToBestQuotaAccount":
      guard let best = bestQuotaAccount(excluding: activeAccountId) else {
        throw AppError("No other signed-in account is available")
      }
      _ = try await selectAccount(best.id)
      notice = "Switched to \"\(best.alias)\", the account with the most quota left"
      return try toJsonObj(persistAndEmit())

    case "continueConversationOnBestAccount":
      guard let curId = activeAccountId, let curEntry = warmPool[curId] else {
        throw AppError("Open the Muse account you are chatting with first")
      }
      guard let best = bestQuotaAccount(excluding: curId) else {
        throw AppError("No other signed-in account is available to continue the chat")
      }
      let raw = (try? await curEntry.webView.evaluateJavaScript(MuseScripts.exportConversationJs)) as? String ?? "{}"
      let obj = (try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any]) ?? [:]
      let msgs = (obj["messages"] as? [[String: Any]]) ?? []
      guard !msgs.isEmpty else {
        throw AppError("No conversation found on the current page. Use Continue chat on a conversation page first")
      }
      let recent = msgs.suffix(8)
      var chunks: [String] = []
      for m in recent {
        let role = ((m["role"] as? String) ?? "message").uppercased()
        let content = ((m["content"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        if content.isEmpty { continue }
        chunks.append("[\(role)]: \(String(content.prefix(900)))")
      }
      let joined = String(chunks.joined(separator: "\n\n").prefix(3600))
      let handoff = """
      Here is the context from my previous session. Please pick it up and continue helping (no need to re-summarise the background):

      \(joined)

      ---
      Please confirm you understand the context above. I'll continue with my questions next:
      """
      NSPasteboard.general.clearContents()
      NSPasteboard.general.setString(handoff, forType: .string)

      _ = try await selectAccount(best.id)
      if let targetEntry = warmPool[best.id] {
        for _ in 0..<24 where !targetEntry.ready {
          try? await Task.sleep(nanoseconds: 250_000_000)
        }
        try? await Task.sleep(nanoseconds: 450_000_000)
        _ = try? await targetEntry.webView.evaluateJavaScript(MuseScripts.buildInjectComposerJs(text: handoff, autoSubmit: false))
      }
      notice = "Switched to \"\(best.alias)\" and pasted the recent conversation context into the input box (also copied to the clipboard)"
      return try toJsonObj(persistAndEmit())

    case "upsertQuickPrompt":
      let p = (args.first as? [String: Any]) ?? [:]
      let label = ((p["label"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      let content = ((p["content"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      guard !label.isEmpty, !content.isEmpty else { throw AppError("Command name and content cannot be empty") }
      if let eid = p["id"] as? String, !eid.isEmpty, let idx = store.quickPrompts.firstIndex(where: { $0.id == eid }) {
        store.quickPrompts[idx].label = String(label.prefix(20))
        store.quickPrompts[idx].content = String(content.prefix(2000))
      } else {
        store.quickPrompts.append(QuickPromptRecord(id: "qp-\(UUID().uuidString.prefix(8).lowercased())", label: String(label.prefix(20)), content: String(content.prefix(2000))))
      }
      notice = "Saved shortcut command \"\(label)\""
      return try toJsonObj(persistAndEmit())

    case "deleteQuickPrompt":
      guard let id = args.first as? String else { throw AppError("Missing command ID") }
      store.quickPrompts.removeAll { $0.id == id }
      notice = "Deleted shortcut command"
      return try toJsonObj(persistAndEmit())

    case "openMetaAccountCenter":
      guard let id = args.first as? String else { throw AppError("Missing account ID") }
      if let idx = store.accounts.firstIndex(where: { $0.id == id }) {
        store.accounts[idx].emailLocked = false
      }
      activeAccountId = id
      activeSection = "accounts"
      let entry = try await ensureAccountView(id, foreground: true)
      entry.webView.load(URLRequest(url: URL(string: "https://accountscenter.meta.com/")!))
      layoutWebViews()
      notice = "Opened Meta Account Center (the real sign-in email will sync automatically)"
      return try toJsonObj(persistAndEmit())

    case "openMuseSpaces":
      guard let id = args.first as? String else { throw AppError("Missing account ID") }
      activeAccountId = id
      activeSection = "accounts"
      let entry = try await ensureAccountView(id, foreground: true)
      entry.webView.load(URLRequest(url: URL(string: "https://muse.ai/spaces")!))
      layoutWebViews()
      return try toJsonObj(persistAndEmit())

    case "openExternalUrl":
      if let s = args.first as? String, let u = URL(string: s) { NSWorkspace.shared.open(u) }
      return true

    case "openBlockedNavigation":
      // macOS does not emit lastBlockedNavigation yet, so there is nothing to open.
      return true

    case "revealDownload":
      let p = ((args.first as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      if !p.isEmpty && FileManager.default.fileExists(atPath: p) {
        NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: p)])
      } else {
        let dlDir = FileManager.default.urls(for: .downloadsDirectory, in: .userDomainMask).first
          ?? FileManager.default.homeDirectoryForCurrentUser.appendingPathComponent("Downloads", isDirectory: true)
        NSWorkspace.shared.open(dlDir)
      }
      return true

    case "cancelDownload":
      guard let id = args.first as? String else { return try toJsonObj(makeSnapshot()) }
      if let idx = downloadItems.firstIndex(where: { $0.id == id }) {
        downloadItems[idx].status = "canceled"
        downloadItems[idx].updatedAtMs = nowMs()
      }
      if let dl = liveDownloads.removeValue(forKey: id) {
        _ = await dl.cancel()
      }
      if liveDownloads.isEmpty {
        downloadProgressTimer?.invalidate()
    relayService?.stop()
        downloadProgressTimer = nil
      }
      return try toJsonObj(makeSnapshot())

    case "clearFinishedDownloads":
      downloadItems.removeAll { $0.status != "downloading" }
      return try toJsonObj(makeSnapshot())

    case "updateRelayConfig":
      let p = (args.first as? [String: Any]) ?? [:]
      if let en = p["enabled"] as? Bool { store.settings.relay.enabled = en }
      if let port = p["port"] as? Int, port >= 1024 && port <= 65535 { store.settings.relay.port = port }
      if let rUrl = p["relayUrl"] as? String {
        let trimmed = rUrl.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty {
          store.settings.relay.relayUrl = ""
        } else if let norm = RelayService.normalizeRelayBaseUrl(trimmed) {
          store.settings.relay.relayUrl = norm.wsBase
        } else {
          store.settings.relay.relayUrl = trimmed
        }
      }
      if let mBase = p["mobileBaseUrl"] as? String {
        let trimmed = mBase.trimmingCharacters(in: .whitespacesAndNewlines)
        store.settings.relay.mobileBaseUrl = trimmed.isEmpty ? "https://wisnurafi.github.io/muse-switcher/mobile/" : trimmed
      }
      relayService?.applyConfig(store.settings.relay)
      notice = store.settings.relay.enabled ? "Phone Link (Muse Relay) enabled" : "Phone Link disabled"
      return try toJsonObj(persistAndEmit())

    case "testRelayEndpoint":
      let rawUrl = ((args.first as? String) ?? store.settings.relay.relayUrl).trimmingCharacters(in: .whitespacesAndNewlines)
      return await RelayService.testRelayEndpoint(rawUrl: rawUrl)

    case "resetRelaySecrets":
      store.settings.relay.token = generateRandomHex(16)
      store.settings.relay.roomId = generateRandomHex(12)
      store.settings.relay.e2eeKey = generateRelayE2EEKey()
      relayService?.applyConfig(store.settings.relay)
      notice = "Pairing key reset. Existing devices need to scan the code to pair again"
      return try toJsonObj(persistAndEmit())

    case "injectTextToActiveMuse":
      guard let id = activeAccountId else { return ["ok": false, "error": "No Muse account selected"] }
      let text = (args.first as? String) ?? ""
      let autoSub = (args.count > 1 ? args[1] as? Bool : nil) ?? false
      let entry = try await ensureAccountView(id, foreground: true)
      let raw = (try? await entry.webView.evaluateJavaScript(MuseScripts.buildInjectComposerJs(text: text, autoSubmit: autoSub))) as? String ?? "{\"ok\":false,\"error\":\"Injection failed\"}"
      return (try? JSONSerialization.jsonObject(with: Data(raw.utf8))) ?? ["ok": false]

    case "injectTextToAccount":
      let id = ((args.first as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      guard !id.isEmpty, store.accounts.contains(where: { $0.id == id }) else {
        return ["ok": false, "error": "Account not found"]
      }
      let text = (args.count > 1 ? args[1] as? String : nil) ?? ""
      let autoSub = (args.count > 2 ? args[2] as? Bool : nil) ?? false
      let isFg = id == activeAccountId || id == splitSecondaryAccountId
      let entry = try await ensureAccountView(id, foreground: isFg)
      let raw = (try? await entry.webView.evaluateJavaScript(MuseScripts.buildInjectComposerJs(text: text, autoSubmit: autoSub))) as? String ?? "{\"ok\":false,\"error\":\"Injection failed\"}"
      return (try? JSONSerialization.jsonObject(with: Data(raw.utf8))) ?? ["ok": false]

    case "readActiveMuseLatestReply":
      guard let id = activeAccountId else { return ["ok": false, "text": "", "error": "未选中 Muse 账号"] }
      let entry = try await ensureAccountView(id, foreground: false)
      let raw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayReadChatJs)) as? String ?? "{}"
      let obj = (try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any]) ?? [:]
      let msgs = (obj["messages"] as? [[String: Any]]) ?? []
      let latest = msgs.last(where: { ($0["role"] as? String) == "assistant" }) ?? msgs.last
      let text = ((latest?["content"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      return ["ok": !text.isEmpty, "text": text, "accountId": id]

    case "readAccountLatestReply":
      let accountId = ((args.first as? String) ?? "")
        .trimmingCharacters(in: .whitespacesAndNewlines)
      guard !accountId.isEmpty else {
        return ["ok": false, "text": "", "error": "Missing account ID"]
      }
      guard store.accounts.contains(where: { $0.id == accountId }) else {
        return ["ok": false, "text": "", "error": "Account container not ready"]
      }
      let entry = try await ensureAccountView(
        accountId, foreground: accountId == activeAccountId
      )
      let raw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayReadChatJs)) as? String ?? "{}"
      let obj = (try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any]) ?? [:]
      let msgs = (obj["messages"] as? [[String: Any]]) ?? []
      let latest = msgs.last(where: { ($0["role"] as? String) == "assistant" })
      let text = ((latest?["content"] as? String) ?? "")
        .trimmingCharacters(in: .whitespacesAndNewlines)
      return ["ok": !text.isEmpty, "text": text, "accountId": accountId]

    case "exportActiveConversation":
      if let expPl = store.plugins.first(where: { $0.id == "builtin-conversation-exporter" }), !expPl.enabled {
        throw AppError("Enable the \"Export Muse Chat to Markdown\" plugin under Skills & Plugins first")
      }
      guard let id = activeAccountId, let entry = warmPool[id] else { throw AppError("Open a Muse account first") }
      guard let raw = (try? await entry.webView.evaluateJavaScript(MuseScripts.exportConversationJs)) as? String,
            let obj = try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any],
            (obj["ok"] as? Bool) == true,
            let msgs = obj["messages"] as? [[String: Any]], !msgs.isEmpty else {
        throw AppError("No exportable conversation on the current page")
      }
      let accName = store.accounts.first(where: { $0.id == id })?.alias ?? "Muse"
      var lines = ["# \((obj["title"] as? String) ?? "Muse Conversation")", "", "- Account: \(accName)", "- Page: \((obj["url"] as? String) ?? "https://muse.ai/")", "", "---", ""]
      for m in msgs {
        lines.append("### \((m["role"] as? String ?? "MESSAGE").uppercased())")
        lines.append("")
        lines.append((m["content"] as? String) ?? "")
        lines.append("")
      }
      let panel = NSSavePanel()
      panel.nameFieldStringValue = "muse-chat.md"
      panel.allowedContentTypes = [.plainText]
      if panel.runModal() == .OK, let url = panel.url {
        try lines.joined(separator: "\n").write(to: url, atomically: true, encoding: .utf8)
        notice = "Exported \(msgs.count) conversation segments to \(url.lastPathComponent)"
        emitSnapshot()
        return ["savedPath": url.path, "messageCount": msgs.count]
      }
      return ["messageCount": msgs.count]

    // MARK: Group Chat
    case "selectGroupChat":
      activeSection = "groups"
      if let gid = args.first as? String, store.groupChats.contains(where: { $0.id == gid }) { activeGroupId = gid }
      else { activeGroupId = store.groupChats.first?.id }
      layoutWebViews()
      let snap = makeSnapshot()
      emitSnapshot(snap)
      return try toJsonObj(snap)

    case "createGroupChat":
      let name = ((args.first as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      guard !name.isEmpty else { throw AppError("Group chat name cannot be empty") }
      let members = try decodeArg(args.count > 1 ? args[1] : nil, as: [MemberKey].self)
      guard !members.isEmpty else { throw AppError("Select at least 1 group member") }
      let gid = UUID().uuidString.lowercased()
      store.groupChats.append(GroupChatRecord(
        id: gid, name: String(name.prefix(32)), members: members, createdAtMs: nowMs(),
        messages: [], sharedContext: "", sharedSkills: [], memberRoles: [],
        workflowMode: "parallel", maxRelayHops: 2, threadBindings: []
      ))
      activeGroupId = gid
      activeSection = "groups"
      layoutWebViews()
      return try toJsonObj(persistAndEmit())

    case "updateGroupChat":
      guard let gid = args.first as? String, let idx = store.groupChats.firstIndex(where: { $0.id == gid }) else { throw AppError("Group chat not found") }
      let name = ((args[1] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      let members = try decodeArg(args[2], as: [MemberKey].self)
      guard !name.isEmpty, !members.isEmpty else { throw AppError("Name and members cannot be empty") }
      store.groupChats[idx].name = String(name.prefix(32))
      store.groupChats[idx].members = members
      return try toJsonObj(persistAndEmit())

    case "deleteGroupChat":
      guard let gid = args.first as? String, let idx = store.groupChats.firstIndex(where: { $0.id == gid }) else { throw AppError("Group chat not found") }
      store.groupChats.remove(at: idx)
      if activeGroupId == gid { activeGroupId = store.groupChats.first?.id }
      return try toJsonObj(persistAndEmit())

    case "updateGroupKnowledge":
      let p = (args.first as? [String: Any]) ?? [:]
      guard let gid = p["groupId"] as? String, let idx = store.groupChats.firstIndex(where: { $0.id == gid }) else { throw AppError("Group chat not found") }
      store.groupChats[idx].sharedContext = String(((p["sharedContext"] as? String) ?? "").prefix(8000))
      if let skRaw = p["sharedSkills"] { store.groupChats[idx].sharedSkills = try decodeArg(skRaw, as: [GroupSharedSkill].self) }
      if let rlRaw = p["memberRoles"] { store.groupChats[idx].memberRoles = try decodeArg(rlRaw, as: [GroupMemberRole].self) }
      groupContextSynced = groupContextSynced.filter { !$0.key.hasPrefix("\(gid)|") }
      return try toJsonObj(persistAndEmit())

    case "appendGroupSharedContext":
      guard let gid = args.first as? String, let idx = store.groupChats.firstIndex(where: { $0.id == gid }) else { throw AppError("Group chat not found") }
      let snippet = ((args[1] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      guard !snippet.isEmpty else { throw AppError("Shared context content cannot be empty") }
      let prev = store.groupChats[idx].sharedContext.trimmingCharacters(in: .whitespacesAndNewlines)
      store.groupChats[idx].sharedContext = String((prev.isEmpty ? snippet : "\(prev)\n\n\(snippet)").suffix(8000))
      groupContextSynced = groupContextSynced.filter { !$0.key.hasPrefix("\(gid)|") }
      notice = "Saved to shared context"
      return try toJsonObj(persistAndEmit())

    case "pinLatestRoundConclusion":
      guard let gid = args.first as? String, let g = store.groupChats.first(where: { $0.id == gid }) else { throw AppError("Group chat not found") }
      guard let sum = summarizeLatestRound(g) else { throw AppError("No completed replies in the latest round to save") }
      return try await dispatch(method: "appendGroupSharedContext", args: [gid, sum])

    case "updateGroupWorkflow":
      guard let gid = args.first as? String, let idx = store.groupChats.firstIndex(where: { $0.id == gid }) else { throw AppError("Group chat not found") }
      store.groupChats[idx].workflowMode = (args[1] as? String) ?? "parallel"
      store.groupChats[idx].maxRelayHops = max(1, min(3, (args[2] as? Int) ?? 2))
      return try toJsonObj(persistAndEmit())

    case "startGroupNewTopic":
      guard let gid = args.first as? String, let idx = store.groupChats.firstIndex(where: { $0.id == gid }) else { throw AppError("Group chat not found") }
      let keep = (args.count > 1 ? args[1] as? Bool : nil) ?? true
      store.groupChats[idx].messages = []
      store.groupChats[idx].threadBindings = []
      if !keep { store.groupChats[idx].sharedContext = "" }
      groupContextSynced = groupContextSynced.filter { !$0.key.hasPrefix("\(gid)|") }
      notice = keep ? "Started a new topic (shared context kept)" : "Started a new topic"
      return try toJsonObj(persistAndEmit())

    case "sendGroupMessage":
      let p = (args.first as? [String: Any]) ?? [:]
      guard let gid = p["groupId"] as? String else { throw AppError("Missing group chat ID") }
      let content = ((p["content"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      let targets = p["targetMembers"] != nil ? (try? decodeArg(p["targetMembers"], as: [MemberKey].self)) : nil
      let channels = p["autoChannels"] as? [String]
      return try toJsonObj(try await sendGroupMessage(groupId: gid, content: content, targetMembers: targets, autoChannels: channels))

    case "retryGroupMessage":
      guard let gid = args.first as? String, let mid = args[1] as? String else { throw AppError("Missing parameter") }
      return try toJsonObj(try await retryGroupMessage(groupId: gid, messageId: mid))

    // MARK: Team Room
    case "selectTeam":
      activeSection = "team"
      activeGroupId = args.first as? String
      layoutWebViews()
      let snap = makeSnapshot()
      emitSnapshot(snap)
      return try toJsonObj(snap)

    case "createTeam":
      let p = (args.first as? [String: Any]) ?? [:]
      let name = ((p["name"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      let members = (try? decodeArg(p["members"], as: [MemberKey].self)) ?? []
      guard !name.isEmpty, !members.isEmpty else {
        throw AppError("Team name and members are required")
      }
      let requested = try? decodeArg(p["orchestrator"], as: MemberKey.self)
      guard let orchestrator = pickOrchestrator(requested, members: members) else {
        throw AppError("Choose a Muse account as orchestrator")
      }
      try validateTeamMembers(members)
      let teamId = UUID().uuidString.lowercased()
      store.groupChats.insert(GroupChatRecord(
        id: teamId, name: name, members: members, createdAtMs: nowMs(),
        messages: [], sharedContext: "", sharedSkills: [], memberRoles: [],
        workflowMode: "room", maxRelayHops: 8, threadBindings: [],
        orchestrator: orchestrator,
        memberProfiles: defaultTeamProfiles(members: members) { memberBaseName($0) }
      ), at: 0)
      activeGroupId = teamId
      activeSection = "team"
      layoutWebViews()
      return try toJsonObj(persistAndEmit())

    case "updateTeam":
      let p = (args.first as? [String: Any]) ?? [:]
      guard let teamId = p["teamId"] as? String else { throw AppError("Missing teamId") }
      let name = ((p["name"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      let members = (try? decodeArg(p["members"], as: [MemberKey].self)) ?? []
      guard !members.isEmpty else { throw AppError("A team needs at least one member") }
      let requested = try? decodeArg(p["orchestrator"], as: MemberKey.self)
      guard let orchestrator = pickOrchestrator(requested, members: members) else {
        throw AppError("Choose a Muse account as orchestrator")
      }
      try validateTeamMembers(members)
      guard let idx = store.groupChats.firstIndex(where: {
        $0.id == teamId && $0.workflowMode == "room"
      }) else { throw AppError("Team not found") }
      let rawProfiles = (try? decodeArg(p["memberProfiles"], as: [TeamMemberProfile].self)) ?? []
      var baseNames: [String: String] = [:]
      for member in members { baseNames[member.keyId] = memberBaseName(member) }
      let profiles = cleanTeamProfiles(rawProfiles, members: members, baseNames: baseNames)
      if !name.isEmpty { store.groupChats[idx].name = name }
      store.groupChats[idx].members = members
      store.groupChats[idx].orchestrator = orchestrator
      store.groupChats[idx].memberProfiles = profiles
      store.groupChats[idx].memberRoles = profiles.map {
        GroupMemberRole(member: $0.member, role: $0.role)
      }
      return try toJsonObj(persistAndEmit())

    case "deleteTeam":
      guard let teamId = args.first as? String else { throw AppError("Missing team id") }
      let paths = store.groupChats
        .first(where: { $0.id == teamId && $0.workflowMode == "room" })?
        .messages.flatMap { $0.attachments.map(\.path) } ?? []
      store.groupChats.removeAll { $0.id == teamId && $0.workflowMode == "room" }
      if activeGroupId == teamId {
        activeGroupId = store.groupChats.first(where: { $0.workflowMode == "room" })?.id
      }
      for path in paths { try? FileManager.default.removeItem(atPath: path) }
      return try toJsonObj(persistAndEmit())

    case "sendTeamMessage":
      let p = (args.first as? [String: Any]) ?? [:]
      return try toJsonObj(try sendTeamMessage(payload: p))

    case "deleteTeamMessage":
      guard let teamId = args.first as? String, args.count > 1,
            let messageId = args[1] as? String else { throw AppError("Missing team id") }
      guard let idx = store.groupChats.firstIndex(where: {
        $0.id == teamId && $0.workflowMode == "room"
      }) else { throw AppError("Team not found") }
      guard let mIdx = store.groupChats[idx].messages.firstIndex(where: {
        $0.id == messageId && $0.role == "user"
      }) else { throw AppError("Only your own messages can be deleted") }
      let removed = store.groupChats[idx].messages.remove(at: mIdx)
      for att in removed.attachments {
        try? FileManager.default.removeItem(atPath: att.path)
      }
      return try toJsonObj(persistAndEmit())

    case "toggleTeamReaction":
      guard let teamId = args.first as? String, args.count > 2,
            let messageId = args[1] as? String else { throw AppError("Missing team id") }
      let emoji = ((args[2] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      guard !emoji.isEmpty, emoji.count <= 8 else { throw AppError("Choose a reaction") }
      guard let idx = store.groupChats.firstIndex(where: {
        $0.id == teamId && $0.workflowMode == "room"
      }) else { throw AppError("Team not found") }
      guard let mIdx = store.groupChats[idx].messages.firstIndex(where: { $0.id == messageId })
      else { throw AppError("Message not found") }
      if let rIdx = store.groupChats[idx].messages[mIdx].reactions
        .firstIndex(where: { $0.actor == nil && $0.emoji == emoji }) {
        store.groupChats[idx].messages[mIdx].reactions.remove(at: rIdx)
      } else {
        store.groupChats[idx].messages[mIdx].reactions.append(TeamReaction(
          emoji: emoji, actor: nil, actorName: "You", createdAtMs: nowMs()
        ))
      }
      return try toJsonObj(persistAndEmit())

    case "retryTeamMessage":
      guard let teamId = args.first as? String, args.count > 1,
            let messageId = args[1] as? String else { throw AppError("Missing team id") }
      return try toJsonObj(try retryTeamMessage(teamId: teamId, messageId: messageId))

    case "createTeamTask":
      let p = (args.first as? [String: Any]) ?? [:]
      guard let teamId = p["teamId"] as? String else { throw AppError("Missing teamId") }
      let title = ((p["title"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      guard !title.isEmpty else { throw AppError("Task title is required") }
      guard let idx = store.groupChats.firstIndex(where: {
        $0.id == teamId && $0.workflowMode == "room"
      }) else { throw AppError("Team not found") }
      let owner = try? decodeArg(p["owner"], as: MemberKey.self)
      if let owner, !store.groupChats[idx].members.contains(owner) {
        throw AppError("Task owner is not in this team")
      }
      let now = nowMs()
      let status = cleanTaskStatus(p["status"] as? String) ?? "backlog"
      let task = TeamTask(
        id: UUID().uuidString.lowercased(), title: title,
        description: ((p["description"] as? String) ?? "")
          .trimmingCharacters(in: .whitespacesAndNewlines),
        status: status, owner: owner, createdBy: nil, createdByName: "You",
        priority: cleanTaskPriority(p["priority"] as? String) ?? "normal",
        projectTag: (p["projectTag"] as? String)
          .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
          .flatMap { $0.isEmpty ? nil : $0 },
        createdAtMs: now, updatedAtMs: now,
        completedAtMs: status == "done" ? now : nil
      )
      store.groupChats[idx].tasks.append(task)
      store.groupChats[idx].taskActivity.append(TeamTaskActivity(
        id: UUID().uuidString.lowercased(), taskId: task.id, type: "created",
        actor: nil, actorName: "You",
        summary: "Created task \"\(title)\"", createdAtMs: now
      ))
      return try toJsonObj(persistAndEmit())

    case "updateTeamTask":
      let p = (args.first as? [String: Any]) ?? [:]
      guard let teamId = p["teamId"] as? String else { throw AppError("Missing teamId") }
      guard let taskId = p["taskId"] as? String else { throw AppError("Missing taskId") }
      guard let idx = store.groupChats.firstIndex(where: {
        $0.id == teamId && $0.workflowMode == "room"
      }) else { throw AppError("Team not found") }
      guard let tIdx = store.groupChats[idx].tasks.firstIndex(where: { $0.id == taskId })
      else { throw AppError("Task not found") }
      let now = nowMs()
      if let rawTitle = p["title"] as? String {
        let title = rawTitle.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !title.isEmpty else { throw AppError("Task title is required") }
        store.groupChats[idx].tasks[tIdx].title = title
      }
      if let description = p["description"] as? String {
        store.groupChats[idx].tasks[tIdx].description =
          description.trimmingCharacters(in: .whitespacesAndNewlines)
      }
      if p.keys.contains("owner") {
        let owner = try? decodeArg(p["owner"], as: MemberKey.self)
        if let owner, !store.groupChats[idx].members.contains(owner) {
          throw AppError("Task owner is not in this team")
        }
        store.groupChats[idx].tasks[tIdx].owner = owner
      }
      if let status = cleanTaskStatus(p["status"] as? String) {
        store.groupChats[idx].tasks[tIdx].completedAtMs = status == "done" ? now : nil
        store.groupChats[idx].tasks[tIdx].status = status
      }
      if let priority = cleanTaskPriority(p["priority"] as? String) {
        store.groupChats[idx].tasks[tIdx].priority = priority
      }
      if p.keys.contains("projectTag") {
        store.groupChats[idx].tasks[tIdx].projectTag = (p["projectTag"] as? String)
          .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
          .flatMap { $0.isEmpty ? nil : $0 }
      }
      store.groupChats[idx].tasks[tIdx].updatedAtMs = now
      let title = store.groupChats[idx].tasks[tIdx].title
      store.groupChats[idx].taskActivity.append(TeamTaskActivity(
        id: UUID().uuidString.lowercased(), taskId: taskId, type: "updated",
        actor: nil, actorName: "You",
        summary: "Updated task \"\(title)\"", createdAtMs: now
      ))
      return try toJsonObj(persistAndEmit())

    case "deleteTeamTask":
      guard let teamId = args.first as? String, args.count > 1,
            let taskId = args[1] as? String else { throw AppError("Missing team id") }
      guard let idx = store.groupChats.firstIndex(where: {
        $0.id == teamId && $0.workflowMode == "room"
      }) else { throw AppError("Team not found") }
      store.groupChats[idx].tasks.removeAll { $0.id == taskId }
      store.groupChats[idx].taskActivity.removeAll { $0.taskId == taskId }
      return try toJsonObj(persistAndEmit())

    case "answerTeamTask":
      let p = (args.first as? [String: Any]) ?? [:]
      guard let teamId = p["teamId"] as? String else { throw AppError("Missing teamId") }
      guard let taskId = p["taskId"] as? String else { throw AppError("Missing taskId") }
      let answer = ((p["answer"] as? String) ?? "")
        .trimmingCharacters(in: .whitespacesAndNewlines)
      guard !answer.isEmpty else { throw AppError("Write an answer first") }
      guard let idx = store.groupChats.firstIndex(where: {
        $0.id == teamId && $0.workflowMode == "room"
      }) else { throw AppError("Team not found") }
      guard let tIdx = store.groupChats[idx].tasks.firstIndex(where: { $0.id == taskId })
      else { throw AppError("Task not found") }
      let teamClone = store.groupChats[idx]
      let eligible = teamEligibleMembers(teamClone, eligibleMembers(for: teamClone))
      store.groupChats[idx].tasks[tIdx].status = "in_progress"
      store.groupChats[idx].tasks[tIdx].updatedAtMs = nowMs()
      let title = store.groupChats[idx].tasks[tIdx].title
      let owner = store.groupChats[idx].tasks[tIdx].owner ?? teamClone.orchestrator
      let ownerName = owner
        .flatMap { key in eligible.first(where: { $0.key == key }) }
        .map { memberDisplayName(teamClone, $0) } ?? "team"
      store.groupChats[idx].taskActivity.append(TeamTaskActivity(
        id: UUID().uuidString.lowercased(), taskId: taskId, type: "answered",
        actor: nil, actorName: "You", summary: answer, createdAtMs: nowMs()
      ))
      return try toJsonObj(try sendTeamMessage(payload: [
        "teamId": teamId,
        "content": "@\(ownerName) Decision for task \"\(title)\": \(answer)",
        "mentions": [Any](),
        "attachments": [Any](),
      ]))

    // MARK: External Agents
    case "upsertExternalAgent":
      let p = (args.first as? [String: Any]) ?? [:]
      let kind = (p["kind"] as? String) ?? "openai_api"
      let name = ((p["name"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      guard !name.isEmpty else { throw AppError("External member name cannot be empty") }
      let id = (p["id"] as? String) ?? UUID().uuidString.lowercased()
      let rec: ExternalAgentRecord
      if kind == "openai_api" {
        let baseUrl = ((p["baseUrl"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        let model = ((p["model"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        guard !baseUrl.isEmpty, !model.isEmpty else { throw AppError("Base URL and Model cannot be empty") }
        rec = ExternalAgentRecord(id: id, kind: kind, name: name, baseUrl: baseUrl, apiKey: (p["apiKey"] as? String) ?? "", model: model, command: "", args: [], workdir: nil, createdAtMs: nowMs())
      } else {
        let cmd = ((p["command"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        guard !cmd.isEmpty else { throw AppError("CLI command cannot be empty") }
        rec = ExternalAgentRecord(id: id, kind: kind, name: name, baseUrl: "", apiKey: "", model: "", command: cmd, args: (p["args"] as? [String]) ?? [], workdir: p["workdir"] as? String, createdAtMs: nowMs())
      }
      if let idx = store.externalAgents.firstIndex(where: { $0.id == id }) { store.externalAgents[idx] = rec }
      else { store.externalAgents.append(rec) }
      return try toJsonObj(persistAndEmit())

    case "deleteExternalAgent":
      guard let id = args.first as? String, let idx = store.externalAgents.firstIndex(where: { $0.id == id }) else { throw AppError("External member not found") }
      let key = store.externalAgents.remove(at: idx).memberKey
      for i in store.groupChats.indices {
        store.groupChats[i].members.removeAll { $0 == key }
        store.groupChats[i].memberProfiles.removeAll { $0.member == key }
        store.groupChats[i].memberRoles.removeAll { $0.member == key }
      }
      return try toJsonObj(persistAndEmit())

    // MARK: Skills & Plugins
    case "upsertSkill":
      let p = (args.first as? [String: Any]) ?? [:]
      let name = ((p["name"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      let content = ((p["content"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      guard !name.isEmpty, !content.isEmpty else { throw AppError("Skill name and content cannot be empty") }
      let slug = slugifySkillName(((p["slug"] as? String) ?? "").isEmpty ? name : (p["slug"] as! String))
      if let eid = p["id"] as? String, let idx = store.skills.firstIndex(where: { $0.id == eid }) {
        store.skills[idx].name = String(name.prefix(48))
        store.skills[idx].slug = slug
        store.skills[idx].description = String(((p["description"] as? String) ?? "").prefix(160))
        store.skills[idx].category = String(((p["category"] as? String) ?? "Custom").prefix(24))
        store.skills[idx].scope = (p["scope"] as? String) ?? store.skills[idx].scope
        store.skills[idx].content = String(content.prefix(6000))
        store.skills[idx].updatedAtMs = nowMs()
      } else {
        store.skills.insert(SkillRecord(
          id: UUID().uuidString.lowercased(), name: String(name.prefix(48)), slug: slug,
          description: String(((p["description"] as? String) ?? "").prefix(160)),
          category: String(((p["category"] as? String) ?? "Custom").prefix(24)),
          content: String(content.prefix(6000)), enabled: (p["enabled"] as? Bool) ?? true,
          scope: (p["scope"] as? String) ?? "global", sourcePath: nil, pluginId: nil, updatedAtMs: nowMs()
        ), at: 0)
      }
      await syncPluginsToAllViews()
      return try toJsonObj(persistAndEmit())

    case "toggleSkill":
      guard let id = args.first as? String, let idx = store.skills.firstIndex(where: { $0.id == id }) else { throw AppError("Skill not found") }
      store.skills[idx].enabled = (args[1] as? Bool) ?? true
      await syncPluginsToAllViews()
      return try toJsonObj(persistAndEmit())

    case "deleteSkill":
      guard let id = args.first as? String else { throw AppError("Skill not found") }
      store.skills.removeAll { $0.id == id }
      await syncPluginsToAllViews()
      return try toJsonObj(persistAndEmit())

    case "importSkillMarkdownFiles":
      let panel = NSOpenPanel()
      panel.allowsMultipleSelection = true
      panel.canChooseFiles = true
      panel.allowedContentTypes = [.plainText]
      var imported = 0
      if panel.runModal() == .OK {
        for url in panel.urls {
          if let raw = try? String(contentsOf: url, encoding: .utf8),
             let rec = try? parseSkillMarkdown(raw, fallbackName: url.deletingPathExtension().lastPathComponent, sourcePath: url.path) {
            if let idx = store.skills.firstIndex(where: { $0.slug == rec.slug }) { store.skills[idx] = rec }
            else { store.skills.insert(rec, at: 0) }
            imported += 1
          }
        }
        await syncPluginsToAllViews()
        notice = "Imported \(imported) SKILL.md file(s)"
      }
      return ["snapshot": try toJsonObj(persistAndEmit()), "imported": imported]

    case "scanLocalSkillsFolder":
      var targetUrl: URL? = nil
      if let p = args.first as? String, !p.isEmpty { targetUrl = URL(fileURLWithPath: p) }
      else {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        if panel.runModal() == .OK { targetUrl = panel.url }
      }
      guard let dir = targetUrl else { return ["snapshot": try toJsonObj(makeSnapshot()), "imported": 0, "dirPath": NSNull()] }
      let found = scanLocalSkillsDirectory(dir)
      for rec in found {
        if let idx = store.skills.firstIndex(where: { $0.slug == rec.slug }) { store.skills[idx] = rec }
        else { store.skills.insert(rec, at: 0) }
      }
      store.settings.skillsWatchDir = dir.path
      await syncPluginsToAllViews()
      notice = found.isEmpty ? "No .md / SKILL.md files found in the folder" : "Imported \(found.count) skills by scanning \(dir.lastPathComponent)"
      return ["snapshot": try toJsonObj(persistAndEmit()), "imported": found.count, "dirPath": dir.path]

    case "exportSkillMarkdown":
      guard let id = args.first as? String, let sk = store.skills.first(where: { $0.id == id }) else { throw AppError("Skill not found") }
      let panel = NSSavePanel()
      panel.nameFieldStringValue = "\(sk.slug)-SKILL.md"
      if panel.runModal() == .OK, let url = panel.url {
        try serializeSkillMarkdown(sk).write(to: url, atomically: true, encoding: .utf8)
        notice = "Exported \(url.lastPathComponent)"
        emitSnapshot()
        return ["savedPath": url.path]
      }
      return ["savedPath": NSNull()]

    case "attachSkillToGroup":
      guard let sid = args.first as? String, let gid = args[1] as? String,
            let sk = store.skills.first(where: { $0.id == sid }),
            let idx = store.groupChats.firstIndex(where: { $0.id == gid }) else { throw AppError("Skill or group chat not found") }
      if let sIdx = store.groupChats[idx].sharedSkills.firstIndex(where: { $0.name == sk.name }) {
        store.groupChats[idx].sharedSkills[sIdx].content = sk.content
        store.groupChats[idx].sharedSkills[sIdx].enabled = true
      } else {
        store.groupChats[idx].sharedSkills.append(GroupSharedSkill(id: UUID().uuidString.lowercased(), name: sk.name, description: sk.description, content: sk.content, enabled: true, globalSkillId: sk.id))
      }
      notice = "Attached \"\(sk.name)\" to group chat \"\(store.groupChats[idx].name)\""
      return try toJsonObj(persistAndEmit())

    case "togglePlugin":
      guard let pid = args.first as? String, let idx = store.plugins.firstIndex(where: { $0.id == pid }) else { throw AppError("Plugin not found") }
      let enabled = (args[1] as? Bool) ?? true
      store.plugins[idx].enabled = enabled
      // Auto-approve is per-account opt-in; this toggle enables nothing.
      if pid == "builtin-auto-approve" { store.settings.autoApprove = false; store.plugins[idx].enabled = false }
      if pid == "builtin-quota-keepalive" { restartSilentSyncTimer() }
      for i in store.skills.indices where store.skills[i].pluginId == pid { store.skills[i].enabled = enabled }
      await syncPluginsToAllViews()
      return try toJsonObj(persistAndEmit())

    case "updatePluginConfig":
      guard let pid = args.first as? String, let idx = store.plugins.firstIndex(where: { $0.id == pid }) else { throw AppError("Plugin not found") }
      if let cfgRaw = args[1] as? [String: Any] {
        for (k, v) in cfgRaw {
          if let b = v as? Bool { store.plugins[idx].config[k] = .bool(b) }
          else if let i = v as? Int { store.plugins[idx].config[k] = .int(i) }
          else if let d = v as? Double { store.plugins[idx].config[k] = .double(d) }
          else if let s = v as? String { store.plugins[idx].config[k] = .string(s) }
        }
      }
      if args.count > 2, let css = args[2] as? String { store.plugins[idx].customCss = css }
      if pid == "builtin-quota-keepalive" {
        if let iv = store.plugins[idx].config["intervalMins"]?.intValue {
          store.settings.silentSyncIntervalMins = max(0, min(120, iv))
          restartSilentSyncTimer()
        }
        if let iso = store.plugins[idx].config["isolateSameProxy"]?.boolValue {
          let prev = store.settings.isolateSameProxyKeepAlive
          store.settings.isolateSameProxyKeepAlive = iso
          if iso && !prev, let activeId = activeAccountId, let activeAcc = store.accounts.first(where: { $0.id == activeId }) {
            releaseSameProxyPeers(for: activeAcc)
          } else if !iso && prev {
            Task { @MainActor [weak self] in
              guard let self, !self.isQuitting else { return }
              await self.prewarmEligibleColdAccounts()
            }
          }
        }
      }
      await syncPluginsToAllViews()
      notice = "Saved settings for plugin \"\(store.plugins[idx].name)\""
      return try toJsonObj(persistAndEmit())

    case "installCustomPlugin":
      let raw = (args.first as? String) ?? ""
      let pl = try validateCustomPluginManifest(raw)
      if let idx = store.plugins.firstIndex(where: { $0.id == pl.id }) { store.plugins[idx] = pl }
      else { store.plugins.append(pl) }
      if let bundled = pl.bundledSkills {
        store.skills.removeAll { $0.pluginId == pl.id }
        for bs in bundled {
          store.skills.insert(SkillRecord(
            id: UUID().uuidString.lowercased(), name: bs.name, slug: bs.slug ?? slugifySkillName(bs.name),
            description: bs.description, category: bs.category ?? pl.name, content: bs.content,
            enabled: pl.enabled, scope: "global", sourcePath: nil, pluginId: pl.id, updatedAtMs: nowMs()
          ), at: 0)
        }
      }
      await syncPluginsToAllViews()
      notice = "Installed plugin \"\(pl.name) v\(pl.version)\""
      return try toJsonObj(persistAndEmit())

    case "importPluginJsonFile":
      let panel = NSOpenPanel()
      panel.allowedContentTypes = [.json]
      if panel.runModal() == .OK, let url = panel.url, let raw = try? String(contentsOf: url, encoding: .utf8) {
        let pl = try validateCustomPluginManifest(raw)
        let snap = try await dispatch(method: "installCustomPlugin", args: [raw])
        return ["snapshot": snap, "pluginName": pl.name]
      }
      return ["snapshot": try toJsonObj(makeSnapshot()), "pluginName": NSNull()]

    case "exportPluginJson":
      guard let pid = args.first as? String, let pl = store.plugins.first(where: { $0.id == pid }) else { throw AppError("Plugin not found") }
      let panel = NSSavePanel()
      panel.nameFieldStringValue = "\(pl.id).muse-plugin.json"
      if panel.runModal() == .OK, let url = panel.url {
        let enc = JSONEncoder(); enc.outputFormatting = [.prettyPrinted]
        try enc.encode(pl).write(to: url)
        notice = "Exported plugin \"\(pl.name)\""
        emitSnapshot()
        return ["savedPath": url.path]
      }
      return ["savedPath": NSNull()]

    case "deletePlugin":
      guard let pid = args.first as? String, let idx = store.plugins.firstIndex(where: { $0.id == pid }) else { throw AppError("Plugin not found") }
      if store.plugins[idx].builtin { throw AppError("Built-in plugins cannot be deleted") }
      let name = store.plugins.remove(at: idx).name
      store.skills.removeAll { $0.pluginId == pid }
      await syncPluginsToAllViews()
      notice = "Uninstalled plugin \"\(name)\""
      return try toJsonObj(persistAndEmit())

    case "runPluginWebhook":
      guard let pid = args.first as? String, let wid = args[1] as? String,
            let pl = store.plugins.first(where: { $0.id == pid && $0.enabled }),
            let action = pl.webhooks?.first(where: { $0.id == wid }) else { throw AppError("Webhook action unavailable") }
      let input = (args.count > 2 ? args[2] as? String : nil) ?? ""
      let accName = store.accounts.first(where: { $0.id == activeAccountId })?.alias ?? ""
      let curUrl = activeAccountId.flatMap { warmPool[$0]?.webView.url?.absoluteString } ?? "https://muse.ai/"
      let out = try await executePluginWebhook(action: action, input: input, account: accName, url: curUrl)
      if action.insertMode == "copy" {
        NSPasteboard.general.clearContents(); NSPasteboard.general.setString(out, forType: .string)
        notice = "Webhook result copied"
      } else if action.insertMode == "append_composer", activeAccountId != nil {
        _ = try? await dispatch(method: "injectTextToActiveMuse", args: [out, false])
        notice = "Webhook result pasted into the Muse input box"
      } else {
        notice = "Webhook \"\(action.name)\" ran successfully"
      }
      emitSnapshot()
      return ["output": out]

    // MARK: Settings & Adapters
    case "saveSiteAdapterOverrides":
      let raw = ((args.first as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
      if raw.isEmpty {
        store.siteAdapterOverrides = []
      } else {
        guard let d = raw.data(using: .utf8), let arr = try? JSONDecoder().decode([SiteAdapterConfig].self, from: d) else {
          throw AppError("Invalid site adapter JSON. Enter a SiteAdapterConfig array")
        }
        store.siteAdapterOverrides = arr
      }
      notice = "Site adapter rules updated"
      return try toJsonObj(persistAndEmit())

    case "resetSiteAdapterOverrides":
      store.siteAdapterOverrides = []
      notice = "Restored the default Muse site adapter rules"
      return try toJsonObj(persistAndEmit())

    case "updateSettings":
      let p = (args.first as? [String: Any]) ?? [:]
      if let t = p["theme"] as? String { store.settings.theme = t }
      if let m = p["minimizeToTray"] as? Bool { store.settings.minimizeToTray = m }
      if let g = p["globalShortcut"] as? String { store.settings.globalShortcut = g }
      // Legacy global autoApprove is retired (per-account opt-in only).
      if p["autoApprove"] != nil { store.settings.autoApprove = false }
      var warmLimitChanged = false
      if let lim = p["sameProxyWarmLimit"] as? Int {
        let clamped = max(1, min(MAX_WARM_VIEWS, lim))
        if store.settings.sameProxyWarmLimit != clamped {
          store.settings.sameProxyWarmLimit = clamped
          store.settings.isolateSameProxyKeepAlive = (clamped <= 1)
          warmLimitChanged = true
        }
      } else if let iso = p["isolateSameProxyKeepAlive"] as? Bool {
        if store.settings.isolateSameProxyKeepAlive != iso {
          store.settings.isolateSameProxyKeepAlive = iso
          store.settings.sameProxyWarmLimit = iso ? 1 : max(2, store.settings.sameProxyWarmLimit)
          warmLimitChanged = true
        }
      }
      if warmLimitChanged {
        if let kIdx = store.plugins.firstIndex(where: { $0.id == "builtin-quota-keepalive" }) {
          store.plugins[kIdx].config["isolateSameProxy"] = .bool(store.settings.isolateSameProxyKeepAlive)
        }
        // Enforce new cap across all warm proxy groups
        for acc in store.accounts where warmPool[acc.id] != nil {
          releaseSameProxyPeers(for: acc, reservingNewSlot: false)
        }
        if effectiveSameProxyWarmLimit() > 1 {
          Task { @MainActor [weak self] in
            guard let self, !self.isQuitting else { return }
            await self.prewarmEligibleColdAccounts()
          }
        }
      }
      if let pbg = p["pauseBackgroundConnections"] as? Bool {
        store.settings.pauseBackgroundConnections = pbg
        for (_, entry) in warmPool {
          if !pbg {
            setBackgroundSuspended(entry, false)
          } else if !entry.isForeground && entry.ready {
            scheduleBackgroundHibernate(for: entry, delaySeconds: 0.5)
          }
        }
      }
      if let dn = p["desktopNotifications"] as? Bool { store.settings.desktopNotifications = dn }
      if let iv = p["silentSyncIntervalMins"] as? Int { store.settings.silentSyncIntervalMins = max(0, min(120, iv)) }
      if let acu = p["autoCheckUpdates"] as? Bool { store.settings.autoCheckUpdates = acu }
      restartSilentSyncTimer()
      restartUpdateCheckTimer()
      await syncPluginsToAllViews()
      return try toJsonObj(persistAndEmit())

    case "checkForUpdates":
      let silent = (args.first as? Bool) ?? false
      return try toJsonObj(await performUpdateCheck(silent: silent))

    case "installUpdate":
      return try toJsonObj(try await performAutoInstallUpdate())

    // MARK: Sync & Backup
    case "exportEncryptedBackup":
      let pass = (args.first as? String) ?? ""
      let payload = await buildBackupPayload()
      let env = try encryptBackupPayload(payload, passphrase: pass)
      let panel = NSSavePanel()
      panel.nameFieldStringValue = "muse-switcher-backup.musebackup"
      if panel.runModal() == .OK, let url = panel.url {
        let enc = JSONEncoder(); enc.outputFormatting = [.prettyPrinted]
        try enc.encode(env).write(to: url)
        notice = "Exported \(env.summary.accountCount) accounts (encrypted)"
        emitSnapshot()
        return ["savedPath": url.path, "accountCount": env.summary.accountCount, "cookieAccountCount": env.summary.cookieAccountCount]
      }
      return ["savedPath": NSNull(), "accountCount": env.summary.accountCount, "cookieAccountCount": env.summary.cookieAccountCount]

    case "importEncryptedBackup":
      let pass = (args.first as? String) ?? ""
      let panel = NSOpenPanel()
      if panel.runModal() == .OK, let url = panel.url {
        let raw = try Data(contentsOf: url)
        let payload = try decryptBackupEnvelope(raw, passphrase: pass)
        let summary = await mergeBackupPayload(payload)
        notice = "Incremental import complete: \(summary.addedAccounts) new account(s), \(summary.mergedSkills) skill(s)"
        let snap = persistAndEmit()
        Task { @MainActor [weak self] in
          try? await Task.sleep(nanoseconds: 1_000_000_000)
          await self?.prewarmEligibleColdAccounts()
        }
        return ["snapshot": try toJsonObj(snap), "summary": try toJsonObj(summary)]
      }
      return ["snapshot": try toJsonObj(makeSnapshot()), "summary": NSNull()]

    case "exportAllCookies":
      var entries: [PlainCookieBackupAccount] = []
      var totalCookies = 0
      for acc in store.accounts {
        let cookies = await readCookies(fromAccountId: acc.id)
        totalCookies += cookies.count
        entries.append(PlainCookieBackupAccount(name: acc.alias, email: acc.email, cookies: cookies))
      }
      let stamp = ISO8601DateFormatter().string(from: Date())
      let dayFmt = DateFormatter()
      dayFmt.dateFormat = "yyyy-MM-dd"
      let backup = PlainCookieBackup(app: "Muse Switcher", version: 1, exportedAt: stamp, accounts: entries)
      let savePanel = NSSavePanel()
      savePanel.nameFieldStringValue = "muse-switcher-cookies-\(dayFmt.string(from: Date())).json"
      savePanel.allowedContentTypes = [.json]
      if savePanel.runModal() == .OK, let url = savePanel.url {
        let enc = JSONEncoder(); enc.outputFormatting = [.prettyPrinted, .sortedKeys]
        try enc.encode(backup).write(to: url)
        notice = "Exported \(totalCookies) cookies from \(entries.count) accounts"
        emitSnapshot()
        return ["savedPath": url.path, "accountCount": entries.count, "cookieCount": totalCookies]
      }
      return ["savedPath": NSNull(), "accountCount": entries.count, "cookieCount": totalCookies]

    case "importPlainBackup":
      let openPanel = NSOpenPanel()
      openPanel.allowedContentTypes = [.json]
      if openPanel.runModal() == .OK, let url = openPanel.url {
        let raw = try Data(contentsOf: url)
        let backup = try JSONDecoder().decode(PlainCookieBackup.self, from: raw)
        guard !backup.accounts.isEmpty else { throw AppError("No accounts in this backup file") }
        var added = 0
        var skipped = 0
        var cookieCount = 0
        var knownAliases = Set(store.accounts.map { $0.alias.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() })
        var knownEmails = Set(store.accounts.compactMap { $0.email?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() })
        for item in backup.accounts {
          let aliasKey = item.name.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
          let emailKey = item.email?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
          var isDuplicate = knownAliases.contains(aliasKey)
          if let emailKey = emailKey, knownEmails.contains(emailKey) { isDuplicate = true }
          if isDuplicate {
            skipped += 1
            continue
          }
          knownAliases.insert(aliasKey)
          if let emailKey = emailKey { knownEmails.insert(emailKey) }
          let id = UUID().uuidString.lowercased()
          let exp = summarizeCookieExpiry(item.cookies)
          store.accounts.append(MuseAccountRecord(
            id: id, alias: item.name, email: item.email ?? extractEmailHintFromCookies(item.cookies), displayName: nil,
            note: "", createdAtMs: nowMs(), autoAlias: false, proxyUrl: nil, timezone: nil,
            avatarUrl: nil, quotaText: nil, quotaPercent: nil, quotaDetail: nil,
            authState: item.cookies.isEmpty ? "unknown" : "authenticated",
            cookieExpiresAtMs: exp.expiresAtMs, cookieSessionOnly: exp.sessionOnly, lastSyncedAtMs: nil
          ))
          added += 1
          if !item.cookies.isEmpty { cookieCount += await writeCookies(item.cookies, toAccountId: id) }
        }
        notice = "Imported \(added) account(s) with \(cookieCount) cookies" + (skipped > 0 ? ", skipped \(skipped) duplicate(s)" : "")
        let snap = persistAndEmit()
        Task { @MainActor [weak self] in
          try? await Task.sleep(nanoseconds: 1_000_000_000)
          await self?.prewarmEligibleColdAccounts()
        }
        return ["snapshot": try toJsonObj(snap), "summary": ["addedAccounts": added, "cookieCount": cookieCount, "skippedDuplicates": skipped]]
      }
      return ["snapshot": try toJsonObj(makeSnapshot()), "summary": NSNull()]

    case "importLegacyChromeExport":
      let panel = NSOpenPanel()
      panel.allowedContentTypes = [.json]
      if panel.runModal() == .OK, let url = panel.url {
        let raw = try Data(contentsOf: url)
        let accounts = try parseLegacyChromeExtensionExport(raw)
        for item in accounts {
          let id = UUID().uuidString.lowercased()
          let exp = summarizeCookieExpiry(item.cookies)
          store.accounts.append(MuseAccountRecord(
            id: id, alias: item.alias, email: extractEmailHintFromCookies(item.cookies), displayName: nil,
            note: item.note, createdAtMs: item.savedAt, autoAlias: false, proxyUrl: nil, timezone: nil,
            avatarUrl: nil, quotaText: nil, quotaPercent: nil, quotaDetail: nil,
            authState: item.cookies.isEmpty ? "unknown" : "authenticated",
            cookieExpiresAtMs: exp.expiresAtMs, cookieSessionOnly: exp.sessionOnly, lastSyncedAtMs: nil
          ))
          if !item.cookies.isEmpty { _ = await writeCookies(item.cookies, toAccountId: id) }
        }
        if activeAccountId == nil { activeAccountId = store.accounts.first?.id }
        notice = "Migrated \(accounts.count) Muse accounts from the legacy Chrome extension"
        let snap = persistAndEmit()
        Task { @MainActor [weak self] in
          try? await Task.sleep(nanoseconds: 1_000_000_000)
          await self?.prewarmEligibleColdAccounts()
        }
        return ["snapshot": try toJsonObj(snap), "imported": accounts.count]
      }
      return ["snapshot": try toJsonObj(makeSnapshot()), "imported": 0]

    case "testWebDav":
      let cfg = try decodeArg(args.first, as: WebDavConfig.self)
      store.settings.webdav = cfg
      StorePersistence.saveAtomic(store, to: storeUrl)
      return try toJsonObj(try await testWebDavConnection(cfg))

    case "pushWebDav":
      let cfg = try decodeArg(args.first, as: WebDavConfig.self)
      let pass = (args[1] as? String) ?? ""
      store.settings.webdav = cfg
      StorePersistence.saveAtomic(store, to: storeUrl)
      let res = try await pushEncryptedWebDav(cfg, payload: await buildBackupPayload(), passphrase: pass)
      notice = "Uploaded \(res.accountCount) accounts to WebDAV (encrypted)"
      emitSnapshot()
      return try toJsonObj(res)

    case "pullWebDav":
      let cfg = try decodeArg(args.first, as: WebDavConfig.self)
      let pass = (args[1] as? String) ?? ""
      store.settings.webdav = cfg
      StorePersistence.saveAtomic(store, to: storeUrl)
      let payload = try await pullEncryptedWebDav(cfg, passphrase: pass)
      let summary = await mergeBackupPayload(payload)
      notice = "WebDAV pull & merge complete: \(summary.addedAccounts) new account(s)"
      return ["snapshot": try toJsonObj(persistAndEmit()), "summary": try toJsonObj(summary)]

    default:
      throw AppError("Unknown method: \(method)")
    }
  }

  // MARK: - Group Chat Execution

  private func eligibleMembers(for group: GroupChatRecord) -> [EligibleMember] {
    var out: [EligibleMember] = []
    for m in group.members {
      if m.kind == "muse" {
        if let acc = store.accounts.first(where: { $0.id == m.id }), acc.authState != "logged_out", accountErrors[acc.id] == nil {
          out.append(EligibleMember(key: m, alias: acc.alias))
        }
      } else if let ext = store.externalAgents.first(where: { $0.id == m.id }) {
        out.append(EligibleMember(key: m, alias: ext.name))
      }
    }
    return out
  }

  private func pickAutoChannel(group: GroupChatRecord, channel: String, eligible: [EligibleMember], excluded: [MemberKey]) throws -> EligibleMember {
    let now = nowMs()
    let cands = eligible.filter { $0.key.kind == channel && !excluded.contains($0.key) }
    guard !cands.isEmpty else { throw AppError("No available members under channel \"\(channel)\"") }
    var usable: [(member: EligibleMember, cooldown: Bool, busy: Bool, eval: AccountQuotaEval, last: Int64)] = []
    for m in cands {
      var ev = AccountQuotaEval(depleted: false, stickyOk: true, tier: 3, effectiveUsedPercent: 50)
      if m.key.kind == "muse" {
        guard let acc = store.accounts.first(where: { $0.id == m.key.id }), acc.authState != "logged_out" else { continue }
        ev = evaluateAccountQuota(acc)
      }
      if ev.depleted { continue }
      let k = m.key.keyId
      usable.append((m, (cooldownUntilMs[k] ?? 0) > now, busyMembers.contains(k), ev, lastAssignedMs[k] ?? 0))
    }
    guard !usable.isEmpty else { throw AppError("All accounts under channel \"\(channel)\" have exhausted their quota") }
    if let sticky = stickyChannelAccount["\(group.id):\(channel)"],
       let hit = usable.first(where: { $0.member.key == sticky && !$0.busy && !$0.cooldown && $0.eval.stickyOk }) {
      return hit.member
    }
    usable.sort {
      if $0.cooldown != $1.cooldown { return !$0.cooldown }
      if $0.busy != $1.busy { return !$0.busy }
      if $0.eval.tier != $1.eval.tier { return $0.eval.tier < $1.eval.tier }
      if $0.eval.effectiveUsedPercent != $1.eval.effectiveUsedPercent { return $0.eval.effectiveUsedPercent < $1.eval.effectiveUsedPercent }
      return $0.last < $1.last
    }
    return usable[0].member
  }

  private func sendGroupMessage(groupId: String, content: String, targetMembers: [MemberKey]?, autoChannels: [String]?) async throws -> ManagerSnapshot {
    guard let gIdx = store.groupChats.firstIndex(where: { $0.id == groupId }) else { throw AppError("Group chat not found") }
    guard !content.isEmpty else { throw AppError("Message content cannot be empty") }
    let g = store.groupChats[gIdx]
    let eligible = eligibleMembers(for: g)
    guard !eligible.isEmpty else { throw AppError("No online members available in this group chat") }

    let parsed = parseAtMentions(content, eligible: eligible)
    var dispatchList: [(member: EligibleMember, autoChannel: String?)] = []
    if parsed.mentionAll {
      dispatchList = eligible.map { ($0, nil) }
    } else {
      let explicit = !parsed.keys.isEmpty ? parsed.keys : (targetMembers ?? [])
      for k in explicit {
        if let hit = eligible.first(where: { $0.key == k }), !dispatchList.contains(where: { $0.member.key == k }) {
          dispatchList.append((hit, nil))
        }
      }
      let allChannels = Array(Set((autoChannels ?? []) + parsed.channels))
      for ch in allChannels where !dispatchList.contains(where: { $0.member.key.kind == ch }) {
        let picked = try pickAutoChannel(group: g, channel: ch, eligible: eligible, excluded: dispatchList.map(\.member.key))
        lastAssignedMs[picked.key.keyId] = nowMs()
        dispatchList.append((picked, ch))
      }
      if dispatchList.isEmpty { dispatchList = eligible.map { ($0, nil) } }
    }

    let ts = nowMs()
    store.groupChats[gIdx].messages.append(GroupChatMessage(
      id: UUID().uuidString.lowercased(), role: "user", sender: nil, senderName: "Me",
      content: content, createdAtMs: ts, status: "done", targets: dispatchList.map(\.member.key),
      error: nil, stageLabel: nil, hopDepth: 0, autoRoutedChannel: nil
    ))

    var jobs: [(member: EligibleMember, msgId: String, autoCh: String?)] = []
    let total = dispatchList.count
    for (idx, item) in dispatchList.enumerated() {
      var stage: String? = nil
      if g.workflowMode == "review" && total >= 2 {
        if idx == 0 { stage = "Initial draft" }
        else if idx == total - 1 && total >= 3 { stage = "Final synthesis" }
        else { stage = "Cross review" }
      }
      let mid = UUID().uuidString.lowercased()
      store.groupChats[gIdx].messages.append(GroupChatMessage(
        id: mid, role: "assistant", sender: item.member.key, senderName: item.member.alias,
        content: "", createdAtMs: ts + Int64(idx + 1), status: "queued", targets: [],
        error: nil, stageLabel: stage, hopDepth: 0, autoRoutedChannel: item.autoChannel
      ))
      jobs.append((item.member, mid, item.autoChannel))
    }
    let snap = persistAndEmit()

    if g.workflowMode == "review" && jobs.count >= 2 {
      Task { @MainActor in await runReviewPipeline(groupId: groupId, rawContent: content, jobs: jobs) }
    } else if g.workflowMode == "a2a_relay" {
      let visited = jobs.map(\.member.key)
      for job in jobs where job.member.key.kind == "muse" {
        retainGroupMember(job.member.key.keyId)
      }
      layoutWebViews()
      for job in jobs {
        Task { @MainActor in
          defer { if job.member.key.kind == "muse" { releaseGroupMember(job.member.key.keyId) } }
          await runA2aChain(groupId: groupId, member: job.member, msgId: job.msgId, rawContent: content, hopDepth: 0, visited: visited, autoCh: job.autoCh)
        }
      }
    } else {
      // Reserve all parallel Muse members upfront so sameProxyWarmLimit never evicts a peer mid-flight
      for job in jobs where job.member.key.kind == "muse" {
        retainGroupMember(job.member.key.keyId)
      }
      layoutWebViews()
      for job in jobs {
        Task { @MainActor in
          defer { if job.member.key.kind == "muse" { releaseGroupMember(job.member.key.keyId) } }
          _ = await runMemberTurnWithFailover(groupId: groupId, member: job.member, msgId: job.msgId, rawContent: content, stageInstr: nil, hopDepth: 0, autoCh: job.autoCh)
        }
      }
    }
    return snap
  }

  private func retryGroupMessage(groupId: String, messageId: String) async throws -> ManagerSnapshot {
    guard let gIdx = store.groupChats.firstIndex(where: { $0.id == groupId }),
          let mIdx = store.groupChats[gIdx].messages.firstIndex(where: { $0.id == messageId && $0.role == "assistant" }),
          let sender = store.groupChats[gIdx].messages[mIdx].sender else { throw AppError("No retryable message found") }
    let userContent = store.groupChats[gIdx].messages[..<mIdx].last(where: { $0.role == "user" })?.content ?? ""
    guard !userContent.isEmpty else { throw AppError("Missing original question") }
    let alias = store.groupChats[gIdx].messages[mIdx].senderName
    let autoCh = store.groupChats[gIdx].messages[mIdx].autoRoutedChannel
    store.groupChats[gIdx].messages[mIdx].status = "queued"
    store.groupChats[gIdx].messages[mIdx].content = ""
    store.groupChats[gIdx].messages[mIdx].error = nil
    let snap = persistAndEmit()
    Task { @MainActor in
      _ = await runMemberTurnWithFailover(groupId: groupId, member: EligibleMember(key: sender, alias: alias), msgId: messageId, rawContent: userContent, stageInstr: nil, hopDepth: 0, autoCh: autoCh)
    }
    return snap
  }

  // MARK: - Team Room Execution

  private func memberBaseName(_ key: MemberKey) -> String {
    if key.kind == "muse" {
      return store.accounts.first(where: { $0.id == key.id })?.alias ?? "Muse"
    }
    return store.externalAgents.first(where: { $0.id == key.id })?.name ?? "Agent"
  }

  private func validateTeamMembers(_ members: [MemberKey]) throws {
    for member in members {
      let exists = member.kind == "muse"
        ? store.accounts.contains(where: { $0.id == member.id })
        : store.externalAgents.contains(where: { $0.id == member.id })
      if !exists { throw AppError("One selected team member no longer exists") }
    }
  }

  private func pickOrchestrator(_ requested: MemberKey?, members: [MemberKey]) -> MemberKey? {
    if let requested, requested.kind == "muse", members.contains(requested) {
      return requested
    }
    return members.first(where: { $0.kind == "muse" })
  }

  private func storeTeamAttachments(
    teamId: String,
    raw: [[String: Any]]
  ) throws -> [TeamAttachment] {
    if raw.count > 10 { throw AppError("Attach at most 10 files at once") }
    let dir = userDataDir
      .appendingPathComponent("team-attachments", isDirectory: true)
      .appendingPathComponent(teamId, isDirectory: true)
    do {
      try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    } catch {
      throw AppError("Attachment folder could not be created: \(error.localizedDescription)")
    }
    var total = 0
    var out: [TeamAttachment] = []
    for item in raw {
      let name = ((item["name"] as? String) ?? "attachment")
        .trimmingCharacters(in: .whitespacesAndNewlines)
      var safeName = String(name.map { c -> Character in
        "/\\:*?\"<>|".contains(c) ? "_" : c
      }.prefix(140))
      if safeName.isEmpty { safeName = "attachment" }
      let mimeType = (item["mimeType"] as? String) ?? "application/octet-stream"
      let encoded = (item["dataBase64"] as? String) ?? ""
      guard let bytes = Data(base64Encoded: encoded) else {
        throw AppError("Attachment \(safeName) could not be read")
      }
      if bytes.count > 20 * 1024 * 1024 {
        throw AppError("\(safeName) is larger than 20 MB")
      }
      total += bytes.count
      if total > 50 * 1024 * 1024 {
        throw AppError("Attachments are larger than 50 MB in total")
      }
      let id = UUID().uuidString.lowercased()
      let path = dir.appendingPathComponent("\(id)-\(safeName)")
      do {
        try bytes.write(to: path)
      } catch {
        throw AppError("Attachment could not be saved: \(error.localizedDescription)")
      }
      let preview = mimeType.hasPrefix("image/") && bytes.count <= 1024 * 1024
        ? "data:\(mimeType);base64,\(bytes.base64EncodedString())"
        : nil
      out.append(TeamAttachment(
        id: id, name: safeName, mimeType: mimeType,
        sizeBytes: Int64(bytes.count), path: path.path, previewDataUrl: preview
      ))
    }
    return out
  }

  private func sendTeamMessage(payload: [String: Any]) throws -> ManagerSnapshot {
    guard let teamId = payload["teamId"] as? String else { throw AppError("Missing teamId") }
    let content = ((payload["content"] as? String) ?? "")
      .trimmingCharacters(in: .whitespacesAndNewlines)
    let explicitMentions = (try? decodeArg(payload["mentions"], as: [MemberKey].self)) ?? []
    let replyToId = (payload["replyToId"] as? String).flatMap { $0.isEmpty ? nil : $0 }
    let rawAttachments = ((payload["attachments"] as? [Any]) ?? [])
      .compactMap { $0 as? [String: Any] }
    guard !content.isEmpty || !rawAttachments.isEmpty else {
      throw AppError("Write a message or attach a file first")
    }
    let attachments = try storeTeamAttachments(teamId: teamId, raw: rawAttachments)

    guard let teamIdx = store.groupChats.firstIndex(where: {
      $0.id == teamId && $0.workflowMode == "room"
    }) else { throw AppError("Team not found") }
    let teamClone = store.groupChats[teamIdx]
    let eligible = teamEligibleMembers(teamClone, eligibleMembers(for: teamClone))
    guard !eligible.isEmpty else { throw AppError("No team member is available right now") }
    let targets = routeTeamTargets(
      team: teamClone, eligible: eligible,
      content: content, explicitMentions: explicitMentions
    )

    let triggerId = UUID().uuidString.lowercased()
    let targetKeys = targets.map(\.key)
    store.groupChats[teamIdx].messages.append(GroupChatMessage(
      id: triggerId, role: "user", sender: nil, senderName: "You",
      content: content, createdAtMs: nowMs(), status: "done", targets: targetKeys,
      error: nil, stageLabel: nil, hopDepth: 0, autoRoutedChannel: nil,
      replyToId: replyToId, mentions: targetKeys, reactions: [], attachments: attachments
    ))
    var jobs: [(member: EligibleMember, msgId: String, hopDepth: Int)] = []
    for member in targets {
      let messageId = UUID().uuidString.lowercased()
      store.groupChats[teamIdx].messages.append(GroupChatMessage(
        id: messageId, role: "assistant", sender: member.key, senderName: member.alias,
        content: "", createdAtMs: nowMs(), status: "queued", targets: [],
        error: nil, stageLabel: nil, hopDepth: 0, autoRoutedChannel: nil,
        replyToId: triggerId
      ))
      jobs.append((member, messageId, 0))
    }
    let snap = persistAndEmit()
    Task { @MainActor in
      await runTeamQueue(teamId: teamId, triggerId: triggerId, initialJobs: jobs, attachments: attachments)
    }
    return snap
  }

  private func retryTeamMessage(teamId: String, messageId: String) throws -> ManagerSnapshot {
    guard let teamIdx = store.groupChats.firstIndex(where: {
      $0.id == teamId && $0.workflowMode == "room"
    }) else { throw AppError("Team not found") }
    let teamClone = store.groupChats[teamIdx]
    let eligible = teamEligibleMembers(teamClone, eligibleMembers(for: teamClone))
    guard let mIdx = store.groupChats[teamIdx].messages.firstIndex(where: {
      $0.id == messageId && $0.role == "assistant"
    }) else { throw AppError("Message cannot be retried") }
    guard let sender = store.groupChats[teamIdx].messages[mIdx].sender else {
      throw AppError("Message has no sender")
    }
    guard let member = eligible.first(where: { $0.key == sender }) else {
      throw AppError("That team member is not available")
    }
    guard let triggerId = store.groupChats[teamIdx].messages[mIdx].replyToId
      ?? teamClone.messages.last(where: { $0.role == "user" })?.id else {
      throw AppError("Original message not found")
    }
    let attachments = teamClone.messages.first(where: { $0.id == triggerId })?.attachments ?? []
    store.groupChats[teamIdx].messages[mIdx].status = "queued"
    store.groupChats[teamIdx].messages[mIdx].content = ""
    store.groupChats[teamIdx].messages[mIdx].error = nil
    let snap = persistAndEmit()
    Task { @MainActor in
      await runTeamQueue(
        teamId: teamId, triggerId: triggerId,
        initialJobs: [(member, messageId, 0)], attachments: attachments
      )
    }
    return snap
  }

  private func runTeamQueue(
    teamId: String,
    triggerId: String,
    initialJobs: [(member: EligibleMember, msgId: String, hopDepth: Int)],
    attachments: [TeamAttachment]
  ) async {
    var queue = initialJobs
    // Budget per user-triggered chain; progress refills it, repeats
    // and a hard ceiling stop loops (mirrors TeamTurnBudget in the
    // Tauri engine). A new user message resets it.
    let memberCount = store.groupChats.first(where: { $0.id == teamId })?.members.count ?? queue.count
    var budgetRemaining = min(36, max(18, max(1, memberCount) * 6))
    var turns = 0
    var turnsByMember: [String: Int] = [:]
    var lastReplyByMember: [String: String] = [:]

    while !queue.isEmpty {
      let (member, messageId, hopDepth) = queue.removeFirst()
      if turns >= 64 || budgetRemaining == 0 {
        updateMsg(
          groupId: teamId, msgId: messageId, status: "error",
          error: .some("Team turn limit reached for this message (\(turns) turns used). Send a new message to continue the chain."), persist: true
        )
        continue
      }
      let memberTurns = turnsByMember[member.key.keyId, default: 0]
      if memberTurns >= 16 {
        updateMsg(
          groupId: teamId, msgId: messageId, status: "error",
          error: .some("This teammate already took 16 turns for this message. Send a new message to continue."), persist: true
        )
        continue
      }
      turnsByMember[member.key.keyId] = memberTurns + 1
      turns += 1
      budgetRemaining -= 1

      guard let team = store.groupChats.first(where: {
        $0.id == teamId && $0.workflowMode == "room"
      }) else { return }
      let eligible = teamEligibleMembers(team, eligibleMembers(for: team))
      let prompt = buildTeamPrompt(
        team: team, member: member, eligible: eligible, triggerMessageId: triggerId
      ) + "\n[turn:\(UUID().uuidString.lowercased().prefix(8))]"
      let triggerText = team.messages.first(where: { $0.id == triggerId })?.content ?? ""

      guard let result = await runMemberTurnWithFailover(
        groupId: teamId, member: member, msgId: messageId, rawContent: triggerText,
        stageInstr: nil, hopDepth: hopDepth, autoCh: nil,
        promptOverride: prompt, attachments: attachments
      ) else { continue }
      let actualMember = result.member
      let parsed = parseTeamReply(result.reply)
      let visible = parsed.visible.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        ? "Done."
        : parsed.visible
      let normalizedReply = visible.split(whereSeparator: { $0.isWhitespace }).joined(separator: " ").lowercased()
      let freshReply = normalizedReply.isEmpty || lastReplyByMember[actualMember.key.keyId] != normalizedReply
      if freshReply {
        lastReplyByMember[actualMember.key.keyId] = normalizedReply
        if turns + budgetRemaining < 64 { budgetRemaining += 1 }
      }

      guard let teamIdx = store.groupChats.firstIndex(where: {
        $0.id == teamId && $0.workflowMode == "room"
      }) else { return }
      let teamClone = store.groupChats[teamIdx]
      let eligibleNow = teamEligibleMembers(teamClone, eligibleMembers(for: teamClone))
      let actorName = memberDisplayName(teamClone, actualMember)
      if let mIdx = store.groupChats[teamIdx].messages.firstIndex(where: { $0.id == messageId }) {
        store.groupChats[teamIdx].messages[mIdx].content = visible
        store.groupChats[teamIdx].messages[mIdx].status = "done"
        store.groupChats[teamIdx].messages[mIdx].error = nil
      }
      applyTeamActions(
        team: &store.groupChats[teamIdx], eligible: eligibleNow,
        actor: actualMember.key, actorName: actorName,
        actions: parsed.actions, now: nowMs()
      )
      applyTeamReactions(
        team: &store.groupChats[teamIdx], actor: actualMember.key,
        actorName: actorName, reactions: parsed.reactions, now: nowMs()
      )
      let mentions = parseTeamMentions(visible, eligible: eligibleNow)
      var next: [EligibleMember] = []
      if mentions.mentionAll {
        next = eligibleNow.filter { $0.key != actualMember.key }
      } else {
        for key in mentions.keys where key != actualMember.key {
          if let nextMember = eligibleNow.first(where: { $0.key == key }),
             !next.contains(where: { $0.key == key }) {
            next.append(nextMember)
          }
        }
      }
      if let mIdx = store.groupChats[teamIdx].messages.firstIndex(where: { $0.id == messageId }) {
        store.groupChats[teamIdx].messages[mIdx].mentions = next.map(\.key)
      }
      persistAndEmit()

      if !freshReply { continue }
      for nextMember in next {
        let nextMessageId = UUID().uuidString.lowercased()
        if let idx = store.groupChats.firstIndex(where: {
          $0.id == teamId && $0.workflowMode == "room"
        }) {
          store.groupChats[idx].messages.append(GroupChatMessage(
            id: nextMessageId, role: "assistant", sender: nextMember.key,
            senderName: nextMember.alias, content: "", createdAtMs: nowMs(),
            status: "queued", targets: [], error: nil, stageLabel: nil,
            hopDepth: hopDepth + 1, autoRoutedChannel: nil, replyToId: messageId
          ))
        }
        queue.append((nextMember, nextMessageId, hopDepth + 1))
      }
      if !queue.isEmpty { persistAndEmit() }
    }
  }

  private func updateMsg(groupId: String, msgId: String, status: String? = nil, content: String? = nil, error: String?? = nil, sender: MemberKey? = nil, senderName: String? = nil, persist: Bool = false) {
    guard let gIdx = store.groupChats.firstIndex(where: { $0.id == groupId }),
          let mIdx = store.groupChats[gIdx].messages.firstIndex(where: { $0.id == msgId }) else { return }
    if let status { store.groupChats[gIdx].messages[mIdx].status = status }
    if let content { store.groupChats[gIdx].messages[mIdx].content = content }
    if let error { store.groupChats[gIdx].messages[mIdx].error = error }
    if let sender { store.groupChats[gIdx].messages[mIdx].sender = sender }
    if let senderName { store.groupChats[gIdx].messages[mIdx].senderName = senderName }
    if persist { persistAndEmit() } else { emitSnapshot() }
  }

  private func runReviewPipeline(groupId: String, rawContent: String, jobs: [(member: EligibleMember, msgId: String, autoCh: String?)]) async {
    let draftJob = jobs[0]
    guard let draftRes = await runMemberTurnWithFailover(
      groupId: groupId, member: draftJob.member, msgId: draftJob.msgId, rawContent: rawContent,
      stageInstr: buildReviewStageInstruction(stage: "draft", draftText: "", draftAuthor: draftJob.member.alias),
      hopDepth: 0, autoCh: draftJob.autoCh
    ) else {
      for rest in jobs.dropFirst() { updateMsg(groupId: groupId, msgId: rest.msgId, status: "error", error: .some("Draft failed, review skipped"), persist: true) }
      return
    }
    let hasSynth = jobs.count >= 3
    let critiqueJobs = hasSynth ? Array(jobs[1..<(jobs.count - 1)]) : Array(jobs[1...])
    let critInstr = buildReviewStageInstruction(stage: "critique", draftText: draftRes.reply, draftAuthor: draftRes.member.alias)
    var critiques: [(String, String)] = []
    for cj in critiqueJobs {
      if let res = await runMemberTurnWithFailover(groupId: groupId, member: cj.member, msgId: cj.msgId, rawContent: rawContent, stageInstr: critInstr, hopDepth: 0, autoCh: cj.autoCh) {
        critiques.append((res.member.alias, res.reply))
      }
    }
    if hasSynth, let synthJob = jobs.last {
      let synthInstr = buildReviewStageInstruction(stage: "synthesis", draftText: draftRes.reply, draftAuthor: draftRes.member.alias, critiques: critiques)
      _ = await runMemberTurnWithFailover(groupId: groupId, member: synthJob.member, msgId: synthJob.msgId, rawContent: rawContent, stageInstr: synthInstr, hopDepth: 0, autoCh: synthJob.autoCh)
    }
  }

  private func runA2aChain(groupId: String, member: EligibleMember, msgId: String, rawContent: String, hopDepth: Int, visited: [MemberKey], autoCh: String?) async {
    guard let res = await runMemberTurnWithFailover(groupId: groupId, member: member, msgId: msgId, rawContent: rawContent, stageInstr: nil, hopDepth: hopDepth, autoCh: autoCh),
          let gIdx = store.groupChats.firstIndex(where: { $0.id == groupId }),
          hopDepth < store.groupChats[gIdx].maxRelayHops else { return }
    let eligible = eligibleMembers(for: store.groupChats[gIdx])
    let parsed = parseAtMentions(res.reply, eligible: eligible)
    let nextKeys = parsed.keys.filter { !visited.contains($0) }.prefix(2)
    for nk in nextKeys {
      guard let nextM = eligible.first(where: { $0.key == nk }) else { continue }
      let nextMsgId = UUID().uuidString.lowercased()
      store.groupChats[gIdx].messages.append(GroupChatMessage(
        id: nextMsgId, role: "assistant", sender: nextM.key, senderName: nextM.alias,
        content: "", createdAtMs: nowMs(), status: "queued", targets: [], error: nil,
        stageLabel: "A2A Handoff #\(hopDepth + 1)", hopDepth: hopDepth + 1, autoRoutedChannel: nil
      ))
      persistAndEmit()
      let handoff = "Previous member \"\(res.member.alias)\" is handing off to you:\n---\n\(res.reply.prefix(3200))\n---\nOriginal question: \(rawContent)"
      await runA2aChain(groupId: groupId, member: nextM, msgId: nextMsgId, rawContent: handoff, hopDepth: hopDepth + 1, visited: visited + [nk], autoCh: nil)
    }
  }

  private func runMemberTurnWithFailover(
    groupId: String, member: EligibleMember, msgId: String, rawContent: String,
    stageInstr: String?, hopDepth: Int, autoCh: String?,
    promptOverride: String? = nil, attachments: [TeamAttachment] = []
  ) async -> (member: EligibleMember, reply: String)? {
    if let reply = await runSingleMemberTurn(groupId: groupId, member: member, msgId: msgId, rawContent: rawContent, stageInstr: stageInstr, hopDepth: hopDepth, promptOverride: promptOverride, attachments: attachments) {
      stickyChannelAccount["\(groupId):\(member.key.kind)"] = member.key
      cooldownUntilMs.removeValue(forKey: member.key.keyId)
      return (member, reply)
    }
    cooldownUntilMs[member.key.keyId] = nowMs() + AUTO_ROUTE_COOLDOWN_MS
    guard let ch = autoCh, let g = store.groupChats.first(where: { $0.id == groupId }) else { return nil }
    guard let nextM = try? pickAutoChannel(group: g, channel: ch, eligible: eligibleMembers(for: g), excluded: [member.key]) else { return nil }
    lastAssignedMs[nextM.key.keyId] = nowMs()
    updateMsg(groupId: groupId, msgId: msgId, status: "queued", content: "", error: .some(nil), sender: nextM.key, senderName: nextM.alias, persist: true)
    if let reply2 = await runSingleMemberTurn(groupId: groupId, member: nextM, msgId: msgId, rawContent: rawContent, stageInstr: stageInstr, hopDepth: hopDepth, promptOverride: promptOverride, attachments: attachments) {
      stickyChannelAccount["\(groupId):\(nextM.key.kind)"] = nextM.key
      return (nextM, reply2)
    }
    return nil
  }

  private func retainGroupMember(_ busyKey: String) {
    inFlightGroupCounts[busyKey, default: 0] += 1
    busyMembers.insert(busyKey)
  }

  private func releaseGroupMember(_ busyKey: String) {
    let next = (inFlightGroupCounts[busyKey] ?? 1) - 1
    if next <= 0 {
      inFlightGroupCounts.removeValue(forKey: busyKey)
      busyMembers.remove(busyKey)
    } else {
      inFlightGroupCounts[busyKey] = next
    }
    layoutWebViews()
  }

  private func wakeAndSettleGroupWebView(_ entry: WarmMuseView) async {
    let evalWake: () async -> Bool = {
      guard let raw = (try? await entry.webView.evaluateJavaScript(MuseScripts.wakeGroupWebViewJs)) as? String,
            let obj = try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any] else { return false }
      return (obj["connecting"] as? Bool) == true
    }
    let connecting = await evalWake()
    try? await Task.sleep(nanoseconds: 380_000_000)
    if connecting {
      for _ in 0..<7 {
        try? await Task.sleep(nanoseconds: 450_000_000)
        if !(await evalWake()) { break }
      }
    }
  }

  private func runSingleMemberTurn(
    groupId: String, member: EligibleMember, msgId: String, rawContent: String,
    stageInstr: String?, hopDepth: Int,
    promptOverride: String? = nil, attachments: [TeamAttachment] = []
  ) async -> String? {
    guard let g = store.groupChats.first(where: { $0.id == groupId }) else { return nil }
    let busyKey = member.key.keyId
    retainGroupMember(busyKey)
    layoutWebViews()
    defer { releaseGroupMember(busyKey) }

    // Serialize turns targeting the exact same account so two prompts never collide in one tab
    while activeMemberTurns.contains(busyKey) {
      try? await Task.sleep(nanoseconds: 250_000_000)
    }
    activeMemberTurns.insert(busyKey)
    defer { activeMemberTurns.remove(busyKey) }

    let eligible = eligibleMembers(for: g)
    let fp = "\(g.sharedContext)|\(g.sharedSkills.filter(\.enabled).map(\.name).joined(separator: ","))|\(g.memberRoles.first(where: { $0.member == member.key })?.role ?? "")"
    let syncKey = "\(groupId)|\(busyKey)"
    let includeK = member.key.kind != "muse" || groupContextSynced[syncKey] != fp
    var prompts = buildGroupMemberPrompt(group: g, memberKey: member.key, memberAlias: member.alias, eligible: eligible, rawUserContent: rawContent, stageInstruction: stageInstr, includeKnowledge: includeK, hopDepth: hopDepth)
    if let promptOverride {
      prompts = (systemPrompt: promptOverride, userPrompt: rawContent, combinedWebPrompt: promptOverride)
    }

    updateMsg(groupId: groupId, msgId: msgId, status: "sending", error: .some(nil))

    do {
      if member.key.kind == "api" || member.key.kind == "cli" {
        guard let ext = store.externalAgents.first(where: { $0.id == member.key.id }) else {
          updateMsg(groupId: groupId, msgId: msgId, status: "error", error: .some("External member has been deleted"), persist: true)
          return nil
        }
        var attachmentText = ""
        for attachment in attachments {
          let isText = attachment.mimeType.hasPrefix("text/")
            || attachment.name.hasSuffix(".md")
            || attachment.name.hasSuffix(".json")
            || attachment.name.hasSuffix(".csv")
          if isText, let text = try? String(contentsOfFile: attachment.path, encoding: .utf8) {
            attachmentText += "\n\n[Attachment: \(attachment.name)]\n\(text.prefix(30000))"
          }
        }
        let reply: String
        if ext.kind == "openai_api" {
          reply = try await executeOpenAiApiTurn(agent: ext, systemPrompt: prompts.systemPrompt, userPrompt: prompts.userPrompt + attachmentText) { [weak self] partial in
            Task { @MainActor in self?.updateMsg(groupId: groupId, msgId: msgId, status: "streaming", content: partial) }
          }
        } else {
          reply = try await executeLocalCliTurn(agent: ext, fullPrompt: prompts.combinedWebPrompt + attachmentText) { [weak self] partial in
            Task { @MainActor in self?.updateMsg(groupId: groupId, msgId: msgId, status: "streaming", content: partial) }
          }
        }
        updateMsg(groupId: groupId, msgId: msgId, status: "done", content: reply, error: .some(nil), persist: true)
        return reply
      }

      let entry = try await ensureAccountView(member.key.id, foreground: false)
      setBackgroundSuspended(entry, false)
      layoutWebViews() // Keep active group-chat WKWebView unhidden behind uiWebView so macOS WebKit does not throttle JS/DOM!
      defer {
        entry.lastUsedMs = nowMs()
        if !entry.isForeground && store.settings.pauseBackgroundConnections {
          scheduleBackgroundHibernate(for: entry, delaySeconds: 2.5)
        }
      }
      for _ in 0..<60 where !entry.ready {
        try? await Task.sleep(nanoseconds: 350_000_000)
      }

      if !attachments.isEmpty {
        var payload: [[String: String]] = []
        for attachment in attachments {
          guard let bytes = try? Data(contentsOf: URL(fileURLWithPath: attachment.path)) else {
            updateMsg(groupId: groupId, msgId: msgId, status: "error", error: .some("Attachment could not be read: \(attachment.name)"), persist: true)
            return nil
          }
          payload.append([
            "name": attachment.name,
            "mimeType": attachment.mimeType,
            "dataBase64": bytes.base64EncodedString(),
          ])
        }
        let filesJson = String(
          data: (try? JSONSerialization.data(withJSONObject: payload)) ?? Data("[]".utf8),
          encoding: .utf8
        ) ?? "[]"
        let attachRaw = (try? await entry.webView.evaluateJavaScript(
          MuseScripts.buildAttachFilesJs(filesJson: filesJson)
        )) as? String ?? "{}"
        let attachObj = (try? JSONSerialization.jsonObject(with: Data(attachRaw.utf8)) as? [String: Any]) ?? [:]
        guard (attachObj["ok"] as? Bool) == true else {
          updateMsg(
            groupId: groupId, msgId: msgId, status: "error",
            error: .some((attachObj["error"] as? String) ?? "The Muse composer did not accept the attachments"),
            persist: true
          )
          return nil
        }
        try? await Task.sleep(nanoseconds: 900_000_000)
      }

      for retryRound in 0..<2 {
        await wakeAndSettleGroupWebView(entry)
        let host = entry.webView.url?.host ?? "muse.ai"
        let adapter = resolveAdapterForHost(store.siteAdapterOverrides, host: host)
        let jobId = "job_\(UUID().uuidString.prefix(8))"
        let sendJs = MuseScripts.buildGroupSendJs(adapter: adapter, jobId: jobId, promptText: prompts.combinedWebPrompt)

        var sendObj: [String: Any] = [:]
        for attempt in 0..<20 {
          if let sendRaw = (try? await entry.webView.evaluateJavaScript(sendJs)) as? String,
             let parsed = try? JSONSerialization.jsonObject(with: Data(sendRaw.utf8)) as? [String: Any] {
            sendObj = parsed
            let ok = (parsed["ok"] as? Bool) == true
            let st = (parsed["status"] as? String) ?? "error"
            if ok || (st != "no_composer" && st != "retry_soon") || attempt == 19 {
              break
            }
          }
          try? await Task.sleep(nanoseconds: 500_000_000)
        }

        guard (sendObj["ok"] as? Bool) == true else {
          let st = (sendObj["status"] as? String) ?? "error"
          let finalStatus = (st == "needs_auth" || st == "logged_out") ? "needs_auth" : "error"
          updateMsg(groupId: groupId, msgId: msgId, status: finalStatus, error: .some((sendObj["error"] as? String) ?? "Send failed"), persist: true)
          return nil
        }

        groupContextSynced[syncKey] = fp
        updateMsg(groupId: groupId, msgId: msgId, status: "streaming", content: "", error: .some(nil))

        let pollJs = MuseScripts.buildGroupPollJs(adapter: adapter, jobId: jobId, memberAlias: member.alias)
        var lastRealText = ""
        var lastDisplayed = ""
        var triggerReloadRetry = false

        for _ in 0..<400 {
          try? await Task.sleep(nanoseconds: 450_000_000)
          guard let pollRaw = (try? await entry.webView.evaluateJavaScript(pollJs)) as? String,
                let pObj = try? JSONSerialization.jsonObject(with: Data(pollRaw.utf8)) as? [String: Any] else { continue }
          let state = (pObj["state"] as? String) ?? "streaming"
          let isTransient = (pObj["transient"] as? Bool) ?? false
          let txt = ((pObj["text"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)

          if state == "stalled_retry" {
            if retryRound == 0 {
              triggerReloadRetry = true
              break
            }
            updateMsg(groupId: groupId, msgId: msgId, status: "error", content: "", error: .some("Message stuck in sending for a long time. Check the network on that account's page and retry"), persist: true)
            return nil
          } else if state == "streaming" {
            if !isTransient && !txt.isEmpty {
              lastRealText = txt
              if txt != lastDisplayed {
                lastDisplayed = txt
                updateMsg(groupId: groupId, msgId: msgId, status: "streaming", content: txt)
              }
            } else if isTransient && lastRealText.isEmpty && !txt.isEmpty && txt != lastDisplayed {
              lastDisplayed = txt
              updateMsg(groupId: groupId, msgId: msgId, status: "streaming", content: txt)
            }
          } else if state == "done" {
            let finalReply = !txt.isEmpty ? txt : lastRealText
            updateMsg(groupId: groupId, msgId: msgId, status: "done", content: finalReply, error: .some(nil), persist: true)
            return finalReply
          } else {
            let finalSt = state == "needs_auth" ? "needs_auth" : "error"
            updateMsg(groupId: groupId, msgId: msgId, status: finalSt, content: lastRealText, error: .some((pObj["error"] as? String) ?? "Reply error"), persist: true)
            return nil
          }
        }

        if triggerReloadRetry {
          entry.ready = false
          entry.webView.reload()
          for _ in 0..<40 where !entry.ready {
            try? await Task.sleep(nanoseconds: 350_000_000)
          }
          continue
        }

        if !lastRealText.isEmpty {
          updateMsg(groupId: groupId, msgId: msgId, status: "done", content: lastRealText, error: .some(nil), persist: true)
          return lastRealText
        }
        updateMsg(groupId: groupId, msgId: msgId, status: "error", content: "", error: .some("Timed out waiting for a reply"), persist: true)
        return nil
      }
      return nil
    } catch {
      updateMsg(groupId: groupId, msgId: msgId, status: "error", error: .some(error.localizedDescription), persist: true)
      return nil
    }
  }

  // MARK: - Backup Helpers

  private func buildBackupPayload() async -> BackupPayload {
    var ckMap: [String: [CookieSpec]] = [:]
    for acc in store.accounts { ckMap[acc.id] = await readCookies(fromAccountId: acc.id) }
    // Auto-approve is a local per-device opt-in: never carried by a
    // backup/sync payload (and the plain cookie backup has no such field).
    let strippedAccounts = store.accounts.map { acc -> MuseAccountRecord in
      var copy = acc; copy.setAutoApproveMode("off"); return copy
    }
    return BackupPayload(
      version: 1, exportedAtMs: nowMs(), accounts: strippedAccounts, accountCookies: ckMap,
      groupChats: store.groupChats, externalAgents: store.externalAgents,
      skills: store.skills, plugins: store.plugins, siteAdapterOverrides: store.siteAdapterOverrides
    )
  }

  private func mergeBackupPayload(_ payload: BackupPayload) async -> SyncImportSummary {
    var s = SyncImportSummary(addedAccounts: 0, updatedAccounts: 0, importedCookieAccounts: 0, mergedGroups: 0, mergedExternalAgents: 0, mergedSkills: 0, mergedPlugins: 0)
    for acc in payload.accounts {
      if let idx = store.accounts.firstIndex(where: { $0.id == acc.id }) {
        store.accounts[idx].email = acc.email ?? store.accounts[idx].email
        store.accounts[idx].proxyUrl = acc.proxyUrl ?? store.accounts[idx].proxyUrl
        store.accounts[idx].timezone = acc.timezone ?? store.accounts[idx].timezone
        s.updatedAccounts += 1
      } else {
        var incoming = acc
        incoming.setAutoApproveMode("off")
        store.accounts.append(incoming)
        s.addedAccounts += 1
      }
      if let cookies = payload.accountCookies[acc.id], !cookies.isEmpty {
        let n = await writeCookies(cookies, toAccountId: acc.id)
        if n > 0 { s.importedCookieAccounts += 1 }
      }
    }
    for e in payload.externalAgents where !store.externalAgents.contains(where: { $0.id == e.id }) {
      store.externalAgents.append(e); s.mergedExternalAgents += 1
    }
    for g in payload.groupChats where !store.groupChats.contains(where: { $0.id == g.id }) {
      store.groupChats.append(g); s.mergedGroups += 1
    }
    for sk in payload.skills where !store.skills.contains(where: { $0.slug == sk.slug }) {
      store.skills.append(sk); s.mergedSkills += 1
    }
    for pl in payload.plugins where !pl.builtin && !store.plugins.contains(where: { $0.id == pl.id }) {
      store.plugins.append(pl); s.mergedPlugins += 1
    }
    store.plugins = ensureBuiltinPlugins(store.plugins)
    if activeAccountId == nil { activeAccountId = store.accounts.first?.id }
    await syncPluginsToAllViews()
    return s
  }

  // MARK: - Mobile Relay (LAN HTTP + Remote E2EE WebSocket)

  private func resolveMobileDistDir() -> URL {
    if let resDir = Bundle.main.resourceURL?.appendingPathComponent("mobile", isDirectory: true),
       FileManager.default.fileExists(atPath: resDir.appendingPathComponent("index.html").path) {
      return resDir
    }
    let cwd = URL(fileURLWithPath: FileManager.default.currentDirectoryPath, isDirectory: true)
    let devDir = cwd.appendingPathComponent("dist-mobile", isDirectory: true)
    if FileManager.default.fileExists(atPath: devDir.appendingPathComponent("index.html").path) {
      return devDir
    }
    return cwd.appendingPathComponent("docs/mobile", isDirectory: true)
  }

  private func setupRelayService() {
    let dir = resolveMobileDistDir()
    let svc = RelayService(
      mobileDistDir: dir,
      rpcHandler: { [weak self] method, params in
        guard let self else { return (false, nil, "Desktop app is closing") }
        return await self.handleRelayRpc(method: method, params: params)
      },
      onStateChange: { [weak self] newState in
        guard let self else { return }
        self.relayState = newState
        self.emitSnapshot()
      }
    )
    self.relayService = svc
    svc.applyConfig(store.settings.relay)

    let wsNc = NSWorkspace.shared.notificationCenter
    wsNc.addObserver(forName: NSWorkspace.willSleepNotification, object: nil, queue: .main) { [weak svc] _ in
      svc?.handleSystemSleep()
    }
    wsNc.addObserver(forName: NSWorkspace.didWakeNotification, object: nil, queue: .main) { [weak svc] _ in
      svc?.handleSystemWake()
    }
    wsNc.addObserver(forName: NSWorkspace.screensDidWakeNotification, object: nil, queue: .main) { [weak svc] _ in
      svc?.ensureConnectedOnScreenWake()
    }
  }

  private func resolveMemberDisplayName(_ key: MemberKey) -> String {
    if key.kind == "muse" {
      return store.accounts.first(where: { $0.id == key.id })?.alias ?? "Muse"
    }
    return store.externalAgents.first(where: { $0.id == key.id })?.name ?? key.id
  }

  private func markAccountRelayActive(_ accId: String, ttlMs: Int64 = 18_000) {
    relayActiveUntilMs[accId] = max(relayActiveUntilMs[accId] ?? 0, nowMs() + ttlMs)
    relayCleanupTask?.cancel()
    relayCleanupTask = Task { @MainActor [weak self] in
      try? await Task.sleep(nanoseconds: UInt64(max(1, ttlMs + 800)) * 1_000_000)
      guard let self, !Task.isCancelled, !self.isQuitting else { return }
      let now = nowMs()
      self.relayActiveUntilMs = self.relayActiveUntilMs.filter { $0.value > now }
      self.layoutWebViews()
    }
  }

  private func prepareAccountViewForRelay(_ accId: String) async throws -> WarmMuseView {
    markAccountRelayActive(accId)
    let existed = warmPool[accId] != nil
    let entry = try await ensureAccountView(accId, foreground: false)
    let wasHidden = entry.webView.isHidden
    setBackgroundSuspended(entry, false)
    layoutWebViews()
    if !entry.ready {
      for _ in 0..<24 where !entry.ready {
        try? await Task.sleep(nanoseconds: 250_000_000)
      }
    }
    if wasHidden || !existed {
      _ = try? await entry.webView.evaluateJavaScript(MuseScripts.wakeGroupWebViewJs)
      _ = try? await entry.webView.evaluateJavaScript(MuseScripts.foregroundResumeReflowJs)
      try? await Task.sleep(nanoseconds: 260_000_000)
    } else {
      _ = try? await entry.webView.evaluateJavaScript(MuseScripts.wakeGroupWebViewJs)
    }
    return entry
  }

  func handleChildSpaceBridgeMessage(_ payload: [String: Any]) {
    guard let accId = payload["accountId"] as? String, !accId.isEmpty else { return }
    let w = (payload["frameW"] as? Int) ?? (payload["frameW"] as? NSNumber)?.intValue ?? 0
    let h = (payload["frameH"] as? Int) ?? (payload["frameH"] as? NSNumber)?.intValue ?? 0
    if w > 0 && h > 0 && (w < 180 || h < 140) { return }
    let frameKey = ((payload["frameKey"] as? String) ?? (payload["url"] as? String) ?? "frame").trimmingCharacters(in: .whitespacesAndNewlines)
    var enriched = payload
    enriched["receivedAtMs"] = nowMs()
    var bucket = childSpaceFrames[accId] ?? [:]
    bucket[frameKey.isEmpty ? "frame" : frameKey] = enriched
    if bucket.count > 12 {
      let oldest = bucket.min { (($0.value["receivedAtMs"] as? Int64) ?? 0) < (($1.value["receivedAtMs"] as? Int64) ?? 0) }
      if let k = oldest?.key { bucket.removeValue(forKey: k) }
    }
    childSpaceFrames[accId] = bucket
  }

  private func bestChildSpaceFrame(accId: String, minReceivedAtMs: Int64) -> [String: Any]? {
    guard let bucket = childSpaceFrames[accId], !bucket.isEmpty else { return nil }
    var best: [String: Any]? = nil
    var bestScore: Double = -1
    for (_, item) in bucket {
      let recAt = (item["receivedAtMs"] as? Int64) ?? 0
      if recAt < minReceivedAtMs { continue }
      let htmlLen = ((item["html"] as? String) ?? "").count
      let textLen = (item["visibleTextLen"] as? Int) ?? (item["textLen"] as? Int) ?? 0
      let hasVisual = (item["hasVisual"] as? Bool) ?? false
      if textLen < 6 && !hasVisual && htmlLen < 140 { continue }
      let fw = Double((item["frameW"] as? Int) ?? (item["frameW"] as? NSNumber)?.intValue ?? 400)
      let fh = Double((item["frameH"] as? Int) ?? (item["frameH"] as? NSNumber)?.intValue ?? 400)
      let areaScore = min(fw * fh, 1_500_000) / 10_000.0
      let contentScore = Double(min(textLen, 4000)) * 0.25 + (hasVisual ? 80.0 : 0.0) + Double(min(htmlLen, 40000)) * 0.004
      let score = areaScore + contentScore
      if score > bestScore {
        bestScore = score
        best = item
      }
    }
    return best
  }

  private func collectSpaceDetailPayload(
    accId: String,
    entry: WarmMuseView,
    fallbackTitle: String?,
    startedAtMs: Int64,
    wantSnapshot: Bool,
    maxWaitAttempts: Int
  ) async -> [String: Any] {
    var htmlObj: [String: Any] = [:]
    var chosenChild: [String: Any]? = nil
    let tries = max(1, maxWaitAttempts)
    let minRecAt = startedAtMs - 2500

    for attempt in 0..<tries {
      let raw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayCaptureSpaceHtmlJs)) as? String ?? "{}"
      htmlObj = (try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any]) ?? [:]
      if let child = bestChildSpaceFrame(accId: accId, minReceivedAtMs: minRecAt) {
        chosenChild = child
        break
      }
      let srcdocHtml = (htmlObj["srcdocHtml"] as? String) ?? ""
      if srcdocHtml.count >= 120 && attempt >= 1 {
        break
      }
      let mainVisLen = (htmlObj["visibleTextLen"] as? Int) ?? (htmlObj["textLen"] as? Int) ?? 0
      let mainHasVisual = (htmlObj["hasVisual"] as? Bool) ?? false
      let mainIsChatLike = (htmlObj["isChatLike"] as? Bool) ?? false
      let mainSource = (htmlObj["sourceKind"] as? String) ?? "main"
      let iframeCount = (htmlObj["iframeCount"] as? Int) ?? 0
      if mainSource == "child_iframe" && (mainVisLen >= 10 || mainHasVisual) {
        break
      }
      if iframeCount == 0 && !mainIsChatLike && (mainVisLen >= 40 || (mainVisLen >= 12 && mainHasVisual)) && attempt >= 2 {
        break
      }
      if attempt == 2 || attempt == 5 {
        _ = try? await entry.webView.evaluateJavaScript(MuseScripts.foregroundResumeReflowJs)
      }
      if attempt < tries - 1 {
        try? await Task.sleep(nanoseconds: 480_000_000)
      }
    }

    // Re-check child frame one last time (including slightly older cached frame if same Space didn't reload)
    if chosenChild == nil {
      chosenChild = bestChildSpaceFrame(accId: accId, minReceivedAtMs: startedAtMs - 15_000)
    }

    let viewRaw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayReadSectionViewJs)) as? String ?? "{}"
    let viewObj = (try? JSONSerialization.jsonObject(with: Data(viewRaw.utf8)) as? [String: Any]) ?? [:]
    let chatObj = await readChatWithHydrationRetry(entry, maxAttempts: 1)

    let mainHtml = (htmlObj["html"] as? String) ?? ""
    let mainCss = (htmlObj["css"] as? String) ?? ""
    let mainLinks = (htmlObj["links"] as? [String]) ?? []
    let mainBaseUrl = (htmlObj["baseUrl"] as? String) ?? (viewObj["url"] as? String) ?? (entry.webView.url?.absoluteString ?? "https://muse.ai/")
    let mainHtmlClass = (htmlObj["htmlClass"] as? String) ?? ""
    let mainHtmlTheme = (htmlObj["htmlTheme"] as? String) ?? ""
    let mainHtmlStyle = (htmlObj["htmlStyle"] as? String) ?? ""
    let mainVisTextLen = (htmlObj["visibleTextLen"] as? Int) ?? (htmlObj["textLen"] as? Int) ?? 0
    let mainIsChatLike = (htmlObj["isChatLike"] as? Bool) ?? false
    let mainSummary = (htmlObj["summaryText"] as? String) ?? ""
    let srcdocHtml = (htmlObj["srcdocHtml"] as? String) ?? ""

    let childHtml = (chosenChild?["html"] as? String) ?? ""
    let childCss = (chosenChild?["css"] as? String) ?? ""
    let childLinks = (chosenChild?["links"] as? [String]) ?? []
    let childBaseUrl = (chosenChild?["baseUrl"] as? String) ?? (chosenChild?["url"] as? String) ?? mainBaseUrl
    let childHtmlClass = (chosenChild?["htmlClass"] as? String) ?? ""
    let childHtmlTheme = (chosenChild?["htmlTheme"] as? String) ?? ""
    let childHtmlStyle = (chosenChild?["htmlStyle"] as? String) ?? ""
    let childVisTextLen = (chosenChild?["visibleTextLen"] as? Int) ?? (chosenChild?["textLen"] as? Int) ?? 0
    let childSummary = (chosenChild?["summaryText"] as? String) ?? ""

    let useChild = !childHtml.isEmpty
    let useSrcdoc = !useChild && srcdocHtml.count >= 120
    let finalHtml = useChild ? childHtml : (useSrcdoc ? srcdocHtml : (mainIsChatLike ? "" : mainHtml))
    let finalCss = useChild ? childCss : (useSrcdoc ? "" : mainCss)
    let finalLinks = useChild ? childLinks : (useSrcdoc ? [] : mainLinks)
    let finalBaseUrl = useChild ? childBaseUrl : mainBaseUrl
    let finalHtmlClass = useChild ? childHtmlClass : (useSrcdoc ? "" : mainHtmlClass)
    let finalHtmlTheme = useChild ? childHtmlTheme : (useSrcdoc ? "" : mainHtmlTheme)
    let finalHtmlStyle = useChild ? childHtmlStyle : (useSrcdoc ? "" : mainHtmlStyle)
    let finalVisTextLen = useChild ? childVisTextLen : (useSrcdoc ? srcdocHtml.count : (mainIsChatLike ? 0 : mainVisTextLen))
    let finalBg = useChild ? ((chosenChild?["bodyBg"] as? String) ?? "") : ((htmlObj["bodyBg"] as? String) ?? "")
    let finalColor = useChild ? ((chosenChild?["bodyColor"] as? String) ?? "") : ((htmlObj["bodyColor"] as? String) ?? "")
    let finalSummary = !childSummary.isEmpty ? childSummary : (!mainSummary.isEmpty ? mainSummary : ((viewObj["summaryText"] as? String) ?? ""))
    let cropDict = (htmlObj["cropRect"] as? [String: Any]) ?? (viewObj["cropRect"] as? [String: Any])

    // Extracted into explicitly typed values: CI's Xcode 16.4 Swift times out
    // ("unable to type-check this expression in reasonable time") on large
    // heterogeneous dictionary literals with nested inline literals and long
    // ternary/cast chains. Runtime contents are identical to upstream.
    let childTitle: String? = (chosenChild?["title"] as? String).flatMap { $0.isEmpty ? nil : $0 }
    let spaceTitle: String = (fallbackTitle?.isEmpty == false ? fallbackTitle! : (childTitle ?? (viewObj["title"] as? String) ?? "Spaces"))
    let spaceSource: String = useChild ? "child_iframe" : (useSrcdoc ? "srcdoc_iframe" : ((htmlObj["sourceKind"] as? String) ?? "main"))
    let diag: [String: Any] = [
      "iframeCount": (htmlObj["iframeCount"] as? Int) ?? 0,
      "childFrames": childSpaceFrames[accId]?.count ?? 0,
      "hasSrcdoc": useSrcdoc,
      "mainIsChatLike": mainIsChatLike,
      "source": spaceSource,
    ]
    var payload: [String: Any] = [
      "accountId": accId,
      "title": spaceTitle,
      "url": (viewObj["url"] as? String) ?? (entry.webView.url?.absoluteString ?? "https://muse.ai/"),
      "tabs": (viewObj["tabs"] as? [[String: Any]]) ?? [],
      "items": (viewObj["items"] as? [[String: Any]]) ?? [],
      "actions": (viewObj["actions"] as? [[String: Any]]) ?? [],
      "summaryText": finalSummary,
      "spaceHtml": finalHtml,
      "spaceCss": finalCss,
      "spaceLinks": finalLinks,
      "spaceBaseUrl": finalBaseUrl,
      "spaceHtmlClass": finalHtmlClass,
      "spaceHtmlTheme": finalHtmlTheme,
      "spaceHtmlStyle": finalHtmlStyle,
      "spaceIsFullDoc": useSrcdoc,
      "visibleTextLen": finalVisTextLen,
      "spaceBg": finalBg,
      "spaceColor": finalColor,
      "spaceSource": spaceSource,
      "hasIframe": ((htmlObj["iframeCount"] as? Int) ?? 0) > 0 || ((viewObj["hasIframe"] as? Bool) ?? false),
      "hasCrossOriginIframe": (viewObj["hasCrossOriginIframe"] as? Bool) ?? false,
      "hasComposer": (chatObj["hasComposer"] as? Bool) ?? false,
      "isGenerating": (chatObj["isGenerating"] as? Bool) ?? false,
      "messages": (chatObj["messages"] as? [[String: Any]]) ?? [],
      "diag": diag,
    ]
    if let cropDict {
      payload["cropRect"] = cropDict
    }
    if wantSnapshot || finalHtml.count < 80 {
      if let snap = await captureSpaceSnapshot(entry.webView, cropRectDict: cropDict) {
        payload["snapshotDataUrl"] = snap.dataUrl
        payload["cropRect"] = snap.crop
      }
    }
    return payload
  }

  private func captureSpaceSnapshot(_ webView: WKWebView, cropRectDict: [String: Any]?) async -> (dataUrl: String, crop: [String: Double])? {
    let bounds = webView.bounds
    guard bounds.width >= 100, bounds.height >= 100 else { return nil }
    var cx: CGFloat = 0
    var cy: CGFloat = 0
    var cw: CGFloat = bounds.width
    var ch: CGFloat = bounds.height
    if let dict = cropRectDict {
      let rx = CGFloat((dict["x"] as? NSNumber)?.doubleValue ?? 0)
      let ry = CGFloat((dict["y"] as? NSNumber)?.doubleValue ?? 0)
      let rw = CGFloat((dict["w"] as? NSNumber)?.doubleValue ?? Double(bounds.width))
      let rh = CGFloat((dict["h"] as? NSNumber)?.doubleValue ?? Double(bounds.height))
      if rw >= 160 && rh >= 140 {
        cx = max(0, min(bounds.width - 120, rx))
        cy = max(0, min(bounds.height - 120, ry))
        cw = max(120, min(bounds.width - cx, rw))
        ch = max(120, min(bounds.height - cy, rh))
      }
    }

    let makeSnap = { (targetWidth: Int, quality: CGFloat) async -> Data? in
      let cfg = WKSnapshotConfiguration()
      cfg.rect = CGRect(x: cx, y: cy, width: cw, height: ch)
      cfg.snapshotWidth = NSNumber(value: targetWidth)
      cfg.afterScreenUpdates = true
      guard let img = try? await webView.takeSnapshot(configuration: cfg),
            let cgImg = img.cgImage(forProposedRect: nil, context: nil, hints: nil) else {
        return nil
      }
      let rep = NSBitmapImageRep(cgImage: cgImg)
      return rep.representation(using: .jpeg, properties: [.compressionFactor: quality])
    }

    webView.isHidden = false
    webView.needsLayout = true
    webView.needsDisplay = true
    webView.layoutSubtreeIfNeeded()
    _ = try? await webView.evaluateJavaScript(MuseScripts.foregroundResumeReflowJs)
    try? await Task.sleep(nanoseconds: 140_000_000)

    let idealW = Int(min(max(cw, 380), 760))
    var jpegData = await makeSnap(idealW, 0.72)
    // Detect near-blank white snapshot (< 10KB for a full pane) and retry once after reflow
    if let d = jpegData, d.count < 10_000, cw >= 320, ch >= 320 {
      _ = try? await webView.evaluateJavaScript(MuseScripts.foregroundResumeReflowJs)
      try? await Task.sleep(nanoseconds: 720_000_000)
      if let retried = await makeSnap(idealW, 0.72), retried.count > d.count {
        jpegData = retried
      }
    }
    if let d = jpegData, d.count > 145_000 {
      if let smaller = await makeSnap(min(idealW, 640), 0.54) { jpegData = smaller }
    }
    if let d = jpegData, d.count > 195_000 {
      if let smaller = await makeSnap(min(idealW, 520), 0.44) { jpegData = smaller }
    }
    guard let finalData = jpegData, !finalData.isEmpty else { return nil }
    let b64 = finalData.base64EncodedString()
    return ("data:image/jpeg;base64,\(b64)", ["x": Double(cx), "y": Double(cy), "w": Double(cw), "h": Double(ch)])
  }

  private func dispatchNativeWebViewClick(_ webView: WKWebView, vx: Double, vy: Double) {
    guard let win = webView.window else { return }
    let localY = webView.isFlipped ? CGFloat(vy) : (webView.bounds.height - CGFloat(vy))
    let localPt = NSPoint(x: CGFloat(vx), y: localY)
    let winPt = webView.convert(localPt, to: nil)
    let ts = ProcessInfo.processInfo.systemUptime
    if let down = NSEvent.mouseEvent(
      with: .leftMouseDown,
      location: winPt,
      modifierFlags: [],
      timestamp: ts,
      windowNumber: win.windowNumber,
      context: nil,
      eventNumber: 0,
      clickCount: 1,
      pressure: 1.0
    ) {
      webView.mouseDown(with: down)
    }
    if let up = NSEvent.mouseEvent(
      with: .leftMouseUp,
      location: winPt,
      modifierFlags: [],
      timestamp: ts + 0.03,
      windowNumber: win.windowNumber,
      context: nil,
      eventNumber: 0,
      clickCount: 1,
      pressure: 0.0
    ) {
      webView.mouseUp(with: up)
    }
  }

  private func dispatchNativeWebViewScroll(_ webView: WKWebView, vx: Double, vy: Double, deltaY: Double) {
    guard let win = webView.window else { return }
    // Convert DOM deltaY (positive = scroll down) into macOS wheel delta (negative = scroll down)
    let wheelPixels = Int32(max(-600, min(600, -deltaY)))
    guard let cg = CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 1, wheel1: wheelPixels, wheel2: 0, wheel3: 0) else { return }
    let localY = webView.isFlipped ? CGFloat(vy) : (webView.bounds.height - CGFloat(vy))
    let winPt = webView.convert(NSPoint(x: CGFloat(vx), y: localY), to: nil)
    let screenPt = win.convertPoint(toScreen: winPt)
    if let mainH = NSScreen.screens.first?.frame.height {
      cg.location = CGPoint(x: screenPt.x, y: mainH - screenPt.y)
    }
    if let ev = NSEvent(cgEvent: cg) {
      webView.scrollWheel(with: ev)
    }
  }

  private func ensureMobileMirrorView(_ accId: String) async throws -> MobileMirrorView {
    guard let acc = store.accounts.first(where: { $0.id == accId }) else {
      throw AppError("Account not found")
    }
    let mirrorW: CGFloat = 390
    let mirrorH: CGFloat = 680
    if mobileMirrorWindow == nil {
      let win = NSWindow(
        contentRect: NSRect(x: 0, y: 0, width: mirrorW, height: mirrorH),
        styleMask: [.borderless],
        backing: .buffered,
        defer: false
      )
      win.isOpaque = false
      win.backgroundColor = .white
      win.alphaValue = 0.01
      win.ignoresMouseEvents = true
      win.isExcludedFromWindowsMenu = true
      win.hasShadow = false
      win.collectionBehavior = [.canJoinAllSpaces, .ignoresCycle, .stationary]
      let cv = NSView(frame: NSRect(x: 0, y: 0, width: mirrorW, height: mirrorH))
      cv.wantsLayer = true
      win.contentView = cv
      win.orderBack(nil)
      mobileMirrorWindow = win
      mobileMirrorContainer = cv
    }

    let entry: MobileMirrorView
    if let existing = mobileMirrorPool[accId] {
      existing.lastUsedMs = nowMs()
      entry = existing
    } else {
      if mobileMirrorPool.count >= 3,
         let victim = mobileMirrorPool.values.filter({ $0.accountId != accId }).min(by: { $0.lastUsedMs < $1.lastUsedMs }) {
        victim.webView.stopLoading()
        victim.webView.removeFromSuperview()
        mobileMirrorPool.removeValue(forKey: victim.accountId)
      }
      entry = MobileMirrorView(accountId: accId, account: acc, frame: NSRect(x: 0, y: 0, width: mirrorW, height: mirrorH))
      mobileMirrorPool[accId] = entry
      mobileMirrorContainer?.addSubview(entry.webView)
    }

    activeMobileMirrorAccountId = accId
    for (id, mv) in mobileMirrorPool {
      mv.webView.isHidden = (id != accId)
    }
    mobileMirrorWindow?.orderBack(nil)

    if !entry.ready {
      for _ in 0..<24 where !entry.ready {
        try? await Task.sleep(nanoseconds: 220_000_000)
      }
      try? await Task.sleep(nanoseconds: 350_000_000)
    }
    return entry
  }

  private func fastFrameHash(_ data: Data) -> String {
    var h: UInt64 = 14695981039346656037
    let step = max(1, data.count / 512)
    var i = 0
    data.withUnsafeBytes { raw in
      guard let ptr = raw.bindMemory(to: UInt8.self).baseAddress else { return }
      while i < data.count {
        h ^= UInt64(ptr[i])
        h &*= 1099511628211
        i += step
      }
    }
    h ^= UInt64(data.count)
    h &*= 1099511628211
    return String(h, radix: 16)
  }

  private func captureMobileMirrorFrame(_ webView: WKWebView) async -> (dataUrl: String, hash: String)? {
    let bounds = webView.bounds
    guard bounds.width >= 100, bounds.height >= 100 else { return nil }
    webView.isHidden = false
    webView.needsLayout = true
    webView.needsDisplay = true
    webView.layoutSubtreeIfNeeded()

    let cfg = WKSnapshotConfiguration()
    cfg.rect = bounds
    cfg.snapshotWidth = NSNumber(value: 520)
    // afterScreenUpdates = false prevents WebKit from stalling for seconds on occluded/orderBack windows!
    cfg.afterScreenUpdates = false
    guard let img = try? await webView.takeSnapshot(configuration: cfg),
          let cgImg = img.cgImage(forProposedRect: nil, context: nil, hints: nil) else {
      return nil
    }
    let rep = NSBitmapImageRep(cgImage: cgImg)
    var jpegData = rep.representation(using: .jpeg, properties: [.compressionFactor: 0.58])
    if let d = jpegData, d.count > 85_000 {
      if let smaller = rep.representation(using: .jpeg, properties: [.compressionFactor: 0.42]) {
        jpegData = smaller
      }
    }
    if let d = jpegData, d.count > 130_000 {
      if let smaller = rep.representation(using: .jpeg, properties: [.compressionFactor: 0.32]) {
        jpegData = smaller
      }
    }
    guard let finalData = jpegData, !finalData.isEmpty else { return nil }
    let hash = fastFrameHash(finalData)
    return ("data:image/jpeg;base64,\(finalData.base64EncodedString())", hash)
  }

  private func readChatWithHydrationRetry(_ entry: WarmMuseView, maxAttempts: Int = 6) async -> [String: Any] {
    var lastObj: [String: Any] = [:]
    let tries = max(1, maxAttempts)
    for attempt in 0..<tries {
      let raw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayReadChatJs)) as? String ?? "{}"
      let obj = (try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any]) ?? [:]
      lastObj = obj
      let msgs = (obj["messages"] as? [[String: Any]]) ?? []
      let hasComposer = (obj["hasComposer"] as? Bool) ?? false
      let bodyLen = (obj["bodyLen"] as? Int) ?? 0
      if !msgs.isEmpty { break }
      // If composer is ready and page body has settled after 1 extra pass, accept empty conversation
      if hasComposer && bodyLen >= 80 && attempt >= 2 { break }
      if attempt < tries - 1 {
        try? await Task.sleep(nanoseconds: 450_000_000)
      }
    }
    return lastObj
  }

  private func handleRelayRpc(method: String, params: [String: Any]) async -> (ok: Bool, data: Any?, error: String?) {
    do {
      switch method {
      case "relay.snapshot":
        let accList: [[String: Any]] = store.accounts.map { acc in
          var item: [String: Any] = [
            "id": acc.id,
            "alias": acc.alias,
            "authState": acc.authState,
            "botState": accountBotStates[acc.id] ?? "idle",
            "pinned": acc.pinned,
            "tags": acc.tags,
            "warm": warmPool[acc.id]?.ready ?? false,
          ]
          if let email = acc.email { item["email"] = email }
          if let av = acc.avatarUrl { item["avatarUrl"] = av }
          if let qt = acc.quotaText { item["quotaText"] = qt }
          if let qp = acc.quotaPercent { item["quotaPercent"] = qp }
          if let qd = acc.quotaDetail, let qdObj = try? toJsonObj(qd) { item["quotaDetail"] = qdObj }
          return item
        }
        let grpList: [[String: Any]] = store.groupChats.map { g in
          let members: [[String: Any]] = g.members.map { m in
            ["kind": m.kind, "id": m.id, "name": resolveMemberDisplayName(m)]
          }
          let lastPreview = g.messages.last?.content.trimmingCharacters(in: .whitespacesAndNewlines).prefix(80) ?? ""
          return [
            "id": g.id,
            "name": g.name,
            "workflowMode": g.workflowMode,
            "members": members,
            "messageCount": g.messages.count,
            "lastPreview": String(lastPreview),
          ]
        }
        let qpList: [[String: Any]] = store.quickPrompts.map { qp in
          ["id": qp.id, "label": qp.label, "content": qp.content]
        }
        let hostName = Host.current().localizedName ?? ProcessInfo.processInfo.hostName
        let data: [String: Any] = [
          "hostName": hostName,
          "platform": "darwin",
          "appVersion": currentAppVersion(),
          "activeAccountId": activeAccountId as Any,
          "accounts": accList,
          "groups": grpList,
          "quickPrompts": qpList,
          "ts": nowMs(),
        ]
        return (true, data, nil)

      case "relay.getChat":
        guard let accId = params["accountId"] as? String,
              store.accounts.contains(where: { $0.id == accId }) else {
          return (false, nil, "Account not found")
        }
        let entry = try await prepareAccountViewForRelay(accId)
        let obj = await readChatWithHydrationRetry(entry)
        let data: [String: Any] = [
          "accountId": accId,
          "title": (obj["title"] as? String) ?? "Muse",
          "url": (obj["url"] as? String) ?? (entry.webView.url?.absoluteString ?? "https://muse.ai/"),
          "isGenerating": (obj["isGenerating"] as? Bool) ?? (accountBotStates[accId] == "working"),
          "hasPendingApproval": (obj["hasPendingApproval"] as? Bool) ?? (accountBotStates[accId] == "needs_auth"),
          "messages": (obj["messages"] as? [[String: Any]]) ?? [],
        ]
        return (true, data, nil)

      case "relay.loadEarlierChat":
        guard let accId = params["accountId"] as? String,
              store.accounts.contains(where: { $0.id == accId }) else {
          return (false, nil, "Account not found")
        }
        let entry = try await prepareAccountViewForRelay(accId)
        _ = try? await entry.webView.evaluateJavaScript(MuseScripts.relayScrollEarlierJs)
        try? await Task.sleep(nanoseconds: 700_000_000)
        let obj = await readChatWithHydrationRetry(entry)
        let data: [String: Any] = [
          "accountId": accId,
          "title": (obj["title"] as? String) ?? "Muse",
          "url": (obj["url"] as? String) ?? (entry.webView.url?.absoluteString ?? "https://muse.ai/"),
          "isGenerating": (obj["isGenerating"] as? Bool) ?? (accountBotStates[accId] == "working"),
          "hasPendingApproval": (obj["hasPendingApproval"] as? Bool) ?? (accountBotStates[accId] == "needs_auth"),
          "messages": (obj["messages"] as? [[String: Any]]) ?? [],
        ]
        return (true, data, nil)

      case "relay.sendChat":
        guard let accId = params["accountId"] as? String,
              store.accounts.contains(where: { $0.id == accId }) else {
          return (false, nil, "Account not found")
        }
        let text = ((params["text"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return (false, nil, "Message content cannot be empty") }
        let entry = try await prepareAccountViewForRelay(accId)
        let host = entry.webView.url?.host ?? "muse.ai"
        let adapter = resolveAdapterForHost(store.siteAdapterOverrides, host: host)
        let jobId = "relay_\(UUID().uuidString.prefix(8))"
        let sendJs = MuseScripts.buildGroupSendJs(adapter: adapter, jobId: jobId, promptText: text)
        var okSent = false
        var lastErr = "Send failed. Make sure the account is signed in and the page has finished loading"
        for attempt in 0..<8 {
          if let raw = (try? await entry.webView.evaluateJavaScript(sendJs)) as? String,
             let obj = try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any] {
            if (obj["ok"] as? Bool) == true {
              okSent = true
              break
            }
            let st = (obj["status"] as? String) ?? ""
            lastErr = (obj["error"] as? String) ?? lastErr
            if st != "no_composer" && st != "retry_soon" { break }
          }
          if attempt < 7 { try? await Task.sleep(nanoseconds: 450_000_000) }
        }
        if !okSent { return (false, nil, lastErr) }
        accountBotStates[accId] = "working"
        emitSnapshot()
        return (true, ["sent": true, "accountId": accId], nil)

      case "relay.newChat":
        guard let accId = params["accountId"] as? String,
              store.accounts.contains(where: { $0.id == accId }) else {
          return (false, nil, "Account not found")
        }
        let entry = try await prepareAccountViewForRelay(accId)
        entry.webView.load(URLRequest(url: URL(string: "https://muse.ai/")!))
        return (true, ["ok": true], nil)

      case "relay.listThreads":
        guard let accId = params["accountId"] as? String,
              store.accounts.contains(where: { $0.id == accId }) else {
          return (false, nil, "Account not found")
        }
        let entry = try await prepareAccountViewForRelay(accId)
        var raw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayListThreadsJs)) as? String ?? "{}"
        var obj = (try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any]) ?? [:]
        var threads = (obj["threads"] as? [[String: Any]]) ?? []
        if threads.isEmpty || (threads.count == 1 && ((threads.first?["isSideChat"] as? Bool) != true)) {
          let openRaw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayOpenSideChatsJs)) as? String ?? "{}"
          let openObj = (try? JSONSerialization.jsonObject(with: Data(openRaw.utf8)) as? [String: Any]) ?? [:]
          if (openObj["clicked"] as? Bool) == true {
            try? await Task.sleep(nanoseconds: 550_000_000)
            raw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayListThreadsJs)) as? String ?? "{}"
            obj = (try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any]) ?? [:]
            threads = (obj["threads"] as? [[String: Any]]) ?? []
            if threads.isEmpty {
              try? await Task.sleep(nanoseconds: 500_000_000)
              raw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayListThreadsJs)) as? String ?? "{}"
              obj = (try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any]) ?? [:]
              threads = (obj["threads"] as? [[String: Any]]) ?? []
            }
          }
        }
        let threadsView: [String: Any] = [
          "accountId": accId,
          "url": (obj["url"] as? String) ?? (entry.webView.url?.absoluteString ?? "https://muse.ai/"),
          "title": (obj["title"] as? String) ?? "Muse",
          "threads": threads,
          "sideChats": (obj["sideChats"] as? [[String: Any]]) ?? [],
          "spaces": (obj["spaces"] as? [[String: Any]]) ?? [],
          "navTabs": (obj["navTabs"] as? [[String: Any]]) ?? [],
          "newSideChatLabel": (obj["newSideChatLabel"] as? String) ?? "",
          "newSpaceLabel": (obj["newSpaceLabel"] as? String) ?? "",
        ]
        return (true, threadsView, nil)

      case "relay.listSpaces":
        guard let accId = params["accountId"] as? String,
              store.accounts.contains(where: { $0.id == accId }) else {
          return (false, nil, "Account not found")
        }
        let entry = try await prepareAccountViewForRelay(accId)
        var raw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayListThreadsJs)) as? String ?? "{}"
        var obj = (try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any]) ?? [:]
        var spaces = (obj["spaces"] as? [[String: Any]]) ?? []
        if spaces.isEmpty {
          let openSpRaw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayOpenSpacesJs)) as? String ?? "{}"
          let openSpObj = (try? JSONSerialization.jsonObject(with: Data(openSpRaw.utf8)) as? [String: Any]) ?? [:]
          if (openSpObj["clicked"] as? Bool) == true {
            try? await Task.sleep(nanoseconds: 550_000_000)
            raw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayListThreadsJs)) as? String ?? "{}"
            obj = (try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any]) ?? [:]
            spaces = (obj["spaces"] as? [[String: Any]]) ?? []
          }
        }
        if spaces.isEmpty {
          let openSideRaw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayOpenSideChatsJs)) as? String ?? "{}"
          let openSideObj = (try? JSONSerialization.jsonObject(with: Data(openSideRaw.utf8)) as? [String: Any]) ?? [:]
          if (openSideObj["clicked"] as? Bool) == true {
            try? await Task.sleep(nanoseconds: 550_000_000)
            raw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayListThreadsJs)) as? String ?? "{}"
            obj = (try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any]) ?? [:]
            spaces = (obj["spaces"] as? [[String: Any]]) ?? []
          }
        }
        let viewRaw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayReadSectionViewJs)) as? String ?? "{}"
        let viewObj = (try? JSONSerialization.jsonObject(with: Data(viewRaw.utf8)) as? [String: Any]) ?? [:]
        let spacesView: [String: Any] = [
          "accountId": accId,
          "title": (obj["title"] as? String) ?? "Spaces",
          "url": (obj["url"] as? String) ?? (entry.webView.url?.absoluteString ?? "https://muse.ai/"),
          "spaces": spaces,
          "items": (viewObj["items"] as? [[String: Any]]) ?? [],
          "actions": (viewObj["actions"] as? [[String: Any]]) ?? [],
          "navTabs": (obj["navTabs"] as? [[String: Any]]) ?? (viewObj["navTabs"] as? [[String: Any]]) ?? [],
          "newSpaceLabel": (obj["newSpaceLabel"] as? String) ?? "",
          "summaryText": (viewObj["summaryText"] as? String) ?? "",
          "hasIframe": (viewObj["hasIframe"] as? Bool) ?? false,
        ]
        return (true, spacesView, nil)

      case "relay.openSpace":
        guard let accId = params["accountId"] as? String,
              store.accounts.contains(where: { $0.id == accId }) else {
          return (false, nil, "Account not found")
        }
        let href = (params["href"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
        let label = (params["label"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
        let wantSnap = (params["wantSnapshot"] as? Bool) ?? false
        let entry = try await prepareAccountViewForRelay(accId)
        let hasTarget = (href?.isEmpty == false) || (label?.isEmpty == false)
        let startedAt = nowMs()
        if hasTarget {
          let targetKey = "\(href ?? "")|\(label ?? "")"
          if lastOpenedSpaceKey[accId] != targetKey {
            childSpaceFrames.removeValue(forKey: accId)
            lastOpenedSpaceKey[accId] = targetKey
            _ = try? await entry.webView.evaluateJavaScript("window.__museClearChildSpaces && window.__museClearChildSpaces();")
          }
          let clickJs = MuseScripts.buildRelayClickItemJs(href: href, label: label)
          var raw = (try? await entry.webView.evaluateJavaScript(clickJs)) as? String ?? "{}"
          var res = (try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any]) ?? [:]
          if (res["ok"] as? Bool) != true {
            let openSpRaw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayOpenSpacesJs)) as? String ?? "{}"
            let openSpObj = (try? JSONSerialization.jsonObject(with: Data(openSpRaw.utf8)) as? [String: Any]) ?? [:]
            if (openSpObj["clicked"] as? Bool) != true {
              _ = try? await entry.webView.evaluateJavaScript(MuseScripts.relayOpenSideChatsJs)
            }
            try? await Task.sleep(nanoseconds: 500_000_000)
            raw = (try? await entry.webView.evaluateJavaScript(clickJs)) as? String ?? "{}"
            res = (try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any]) ?? [:]
          }
          if (res["ok"] as? Bool) != true, let h = href, let u = URL(string: h),
             let host = u.host?.lowercased(), host == "muse.ai" || host.hasSuffix(".muse.ai") {
            entry.webView.load(URLRequest(url: u))
          }
          try? await Task.sleep(nanoseconds: 650_000_000)
        } else {
          try? await Task.sleep(nanoseconds: 200_000_000)
        }
        let payload = await collectSpaceDetailPayload(
          accId: accId,
          entry: entry,
          fallbackTitle: label,
          startedAtMs: startedAt,
          wantSnapshot: wantSnap,
          maxWaitAttempts: hasTarget ? 12 : 4
        )
        return (true, payload, nil)

      case "relay.interactSpace":
        guard let accId = params["accountId"] as? String,
              store.accounts.contains(where: { $0.id == accId }) else {
          return (false, nil, "Account not found")
        }
        let action = ((params["action"] as? String) ?? "refresh").lowercased()
        let wantSnap = (params["wantSnapshot"] as? Bool) ?? (action == "tap" || action == "scroll" || action == "snapshot")
        let entry = try await prepareAccountViewForRelay(accId)
        let cropDict = params["cropRect"] as? [String: Any]
        let cx = (cropDict?["x"] as? NSNumber)?.doubleValue ?? 0
        let cy = (cropDict?["y"] as? NSNumber)?.doubleValue ?? 0
        let cw = (cropDict?["w"] as? NSNumber)?.doubleValue ?? Double(entry.webView.bounds.width)
        let ch = (cropDict?["h"] as? NSNumber)?.doubleValue ?? Double(entry.webView.bounds.height)
        let startedAt = nowMs()

        if action == "clickact" {
          let actId = (params["actId"] as? String) ?? ""
          let actLabel = (params["label"] as? String) ?? ""
          _ = try? await entry.webView.evaluateJavaScript(MuseScripts.buildRelayClickActJs(actId: actId, label: actLabel))
          try? await Task.sleep(nanoseconds: 600_000_000)
        } else if action == "tap" {
          let rx = max(0, min(1, (params["rx"] as? NSNumber)?.doubleValue ?? 0.5))
          let ry = max(0, min(1, (params["ry"] as? NSNumber)?.doubleValue ?? 0.5))
          let vx = cx + rx * cw
          let vy = cy + ry * ch
          let tapRaw = (try? await entry.webView.evaluateJavaScript(MuseScripts.buildRelayTapPointJs(x: vx, y: vy))) as? String ?? "{}"
          let tapObj = (try? JSONSerialization.jsonObject(with: Data(tapRaw.utf8)) as? [String: Any]) ?? [:]
          if (tapObj["hitCrossOriginIframe"] as? Bool) == true {
            dispatchNativeWebViewClick(entry.webView, vx: vx, vy: vy)
          }
          try? await Task.sleep(nanoseconds: 550_000_000)
        } else if action == "scroll" {
          let dy = (params["deltaY"] as? NSNumber)?.doubleValue ?? 420
          let vx = cx + cw * 0.5
          let vy = cy + ch * 0.5
          _ = try? await entry.webView.evaluateJavaScript(MuseScripts.buildRelayScrollSpaceJs(x: vx, y: vy, deltaY: dy))
          try? await Task.sleep(nanoseconds: 350_000_000)
        } else {
          try? await Task.sleep(nanoseconds: 250_000_000)
        }

        let prevTitle = (params["title"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
        let payload = await collectSpaceDetailPayload(
          accId: accId,
          entry: entry,
          fallbackTitle: prevTitle,
          startedAtMs: startedAt,
          wantSnapshot: wantSnap,
          maxWaitAttempts: action == "clickact" ? 5 : 3
        )
        return (true, payload, nil)

      case "relay.selectThread":
        guard let accId = params["accountId"] as? String,
              store.accounts.contains(where: { $0.id == accId }) else {
          return (false, nil, "Account not found")
        }
        let href = (params["href"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
        let label = (params["label"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
        let entry = try await prepareAccountViewForRelay(accId)
        let clickJs = MuseScripts.buildRelayClickItemJs(href: href, label: label)
        var raw = (try? await entry.webView.evaluateJavaScript(clickJs)) as? String ?? "{}"
        var res = (try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any]) ?? [:]
        if (res["ok"] as? Bool) != true {
          let openRaw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayOpenSideChatsJs)) as? String ?? "{}"
          let openObj = (try? JSONSerialization.jsonObject(with: Data(openRaw.utf8)) as? [String: Any]) ?? [:]
          if (openObj["clicked"] as? Bool) == true {
            try? await Task.sleep(nanoseconds: 500_000_000)
            raw = (try? await entry.webView.evaluateJavaScript(clickJs)) as? String ?? "{}"
            res = (try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any]) ?? [:]
          }
        }
        if (res["ok"] as? Bool) != true, let h = href, let u = URL(string: h),
           let host = u.host?.lowercased(), host == "muse.ai" || host.hasSuffix(".muse.ai") {
          entry.webView.load(URLRequest(url: u))
        }
        try? await Task.sleep(nanoseconds: 850_000_000)
        let chatObj = await readChatWithHydrationRetry(entry)
        return (true, [
          "accountId": accId,
          "title": (chatObj["title"] as? String) ?? "Muse",
          "url": (chatObj["url"] as? String) ?? (entry.webView.url?.absoluteString ?? "https://muse.ai/"),
          "isGenerating": (chatObj["isGenerating"] as? Bool) ?? (accountBotStates[accId] == "working"),
          "hasPendingApproval": (chatObj["hasPendingApproval"] as? Bool) ?? (accountBotStates[accId] == "needs_auth"),
          "messages": (chatObj["messages"] as? [[String: Any]]) ?? [],
        ], nil)

      case "relay.navigateSection":
        guard let accId = params["accountId"] as? String,
              store.accounts.contains(where: { $0.id == accId }) else {
          return (false, nil, "Account not found")
        }
        let section = ((params["section"] as? String) ?? "spaces").lowercased()
        let customUrl = (params["url"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
        let clickLabel = (params["clickLabel"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)

        if section == "focusdesktop" {
          activeAccountId = accId
          activeSection = "accounts"
          _ = try await ensureAccountView(accId, foreground: true)
          layoutWebViews()
          emitSnapshot()
          return (true, ["ok": true, "section": section], nil)
        }

        let entry = try await prepareAccountViewForRelay(accId)
        switch section {
        case "reload":
          entry.webView.reload()
          try? await Task.sleep(nanoseconds: 900_000_000)
        case "chat":
          _ = try? await entry.webView.evaluateJavaScript(MuseScripts.relayCloseOverlayJs)
          let curUrl = entry.webView.url?.absoluteString ?? ""
          if curUrl.contains("/spaces") || curUrl.contains("/settings") {
            entry.webView.load(URLRequest(url: URL(string: "https://muse.ai/")!))
            try? await Task.sleep(nanoseconds: 850_000_000)
          }
        case "spaces":
          _ = try? await entry.webView.evaluateJavaScript(MuseScripts.relayCloseOverlayJs)
          let curPath = entry.webView.url?.path ?? ""
          if !curPath.hasPrefix("/spaces") {
            let js = MuseScripts.buildRelayClickItemJs(href: "https://muse.ai/spaces", label: "Spaces")
            _ = try? await entry.webView.evaluateJavaScript(js)
            try? await Task.sleep(nanoseconds: 900_000_000)
          }
        case "settings":
          let openRaw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayOpenMuseSettingsJs)) as? String ?? "{}"
          let openObj = (try? JSONSerialization.jsonObject(with: Data(openRaw.utf8)) as? [String: Any]) ?? [:]
          if (openObj["needsSecondClick"] as? Bool) == true {
            try? await Task.sleep(nanoseconds: 420_000_000)
            let r1 = (try? await entry.webView.evaluateJavaScript(MuseScripts.buildRelayClickItemJs(href: nil, label: "设置"))) as? String ?? "{}"
            let o1 = (try? JSONSerialization.jsonObject(with: Data(r1.utf8)) as? [String: Any]) ?? [:]
            if (o1["ok"] as? Bool) != true {
              _ = try? await entry.webView.evaluateJavaScript(MuseScripts.buildRelayClickItemJs(href: nil, label: "Settings"))
            }
          }
          try? await Task.sleep(nanoseconds: 750_000_000)
        case "openitem":
          let js = MuseScripts.buildRelayClickItemJs(href: customUrl, label: clickLabel)
          _ = try? await entry.webView.evaluateJavaScript(js)
          try? await Task.sleep(nanoseconds: 700_000_000)
        default:
          if let uStr = customUrl, let u = URL(string: uStr),
             let host = u.host?.lowercased(), host == "muse.ai" || host.hasSuffix(".muse.ai") {
            entry.webView.load(URLRequest(url: u))
            try? await Task.sleep(nanoseconds: 850_000_000)
          }
        }
        let viewRaw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayReadSectionViewJs)) as? String ?? "{}"
        let viewObj = (try? JSONSerialization.jsonObject(with: Data(viewRaw.utf8)) as? [String: Any]) ?? [:]
        let sectionView: [String: Any] = [
          "accountId": accId,
          "section": section,
          "isDialog": (viewObj["isDialog"] as? Bool) ?? false,
          "title": (viewObj["title"] as? String) ?? "Muse",
          "url": (viewObj["url"] as? String) ?? (entry.webView.url?.absoluteString ?? "https://muse.ai/"),
          "tabs": (viewObj["tabs"] as? [[String: Any]]) ?? [],
          "items": (viewObj["items"] as? [[String: Any]]) ?? [],
          "actions": (viewObj["actions"] as? [[String: Any]]) ?? [],
          "navTabs": (viewObj["navTabs"] as? [[String: Any]]) ?? [],
          "summaryText": (viewObj["summaryText"] as? String) ?? "",
        ]
        return (true, sectionView, nil)

      case "relay.approvePending":
        guard let accId = params["accountId"] as? String,
              let entry = warmPool[accId] else {
          return (false, nil, "This account has not been warmed up yet")
        }
        let raw = (try? await entry.webView.evaluateJavaScript(MuseScripts.relayApprovePendingJs)) as? String ?? "{}"
        let obj = (try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any]) ?? [:]
        if (obj["approved"] as? Bool) == true {
          accountBotStates[accId] = "working"
          emitSnapshot()
        }
        return (true, obj, nil)

      case "relay.switchBest":
        let currentId = params["currentAccountId"] as? String
        let handoff = (params["handoff"] as? Bool) ?? false
        let candidates = store.accounts.filter { $0.authState != "logged_out" && (!handoff || $0.id != currentId) }
        let ranked = candidates.sorted { (a: MuseAccountRecord, b: MuseAccountRecord) -> Bool in
          let qa = evaluateAccountQuota(a)
          let qb = evaluateAccountQuota(b)
          if qa.depleted != qb.depleted { return !qa.depleted && qb.depleted }
          if qa.tier != qb.tier { return qa.tier < qb.tier }
          return qa.effectiveUsedPercent < qb.effectiveUsedPercent
        }
        guard let best = ranked.first ?? store.accounts.first else {
          return (false, nil, "No account available")
        }
        if handoff, let srcId = currentId, let srcEntry = warmPool[srcId] {
          let raw = (try? await srcEntry.webView.evaluateJavaScript(MuseScripts.relayReadChatJs)) as? String ?? "{}"
          if let obj = try? JSONSerialization.jsonObject(with: Data(raw.utf8)) as? [String: Any],
             let msgs = obj["messages"] as? [[String: Any]], !msgs.isEmpty {
            let tail = msgs.suffix(6).map { m -> String in
              let role = (m["role"] as? String) == "user" ? "User" : "Muse"
              let txt = String(((m["content"] as? String) ?? "").prefix(600))
              return "[\(role)] \(txt)"
            }.joined(separator: "\n")
            let prompt = "Here is the background of a conversation I was in the middle of on my previous account. Please pick it up and continue:\n\n\(tail)\n\nPlease confirm you understand the context and are ready to continue."
            let destEntry = try await ensureAccountView(best.id, foreground: false)
            _ = try? await destEntry.webView.evaluateJavaScript(MuseScripts.buildInjectComposerJs(text: prompt, autoSubmit: false))
          }
        } else {
          _ = try? await ensureAccountView(best.id, foreground: false)
        }
        return (true, ["accountId": best.id, "alias": best.alias], nil)

      case "relay.getGroup":
        guard let gid = params["groupId"] as? String,
              let g = store.groupChats.first(where: { $0.id == gid }) else {
          return (false, nil, "Group chat not found")
        }
        let members: [[String: Any]] = g.members.map { ["kind": $0.kind, "id": $0.id, "name": resolveMemberDisplayName($0)] }
        let msgs: [[String: Any]] = g.messages.suffix(80).map { m in
          var item: [String: Any] = [
            "id": m.id,
            "role": m.role,
            "senderName": m.senderName,
            "content": m.content,
            "status": m.status,
            "createdAtMs": m.createdAtMs,
          ]
          if let err = m.error { item["error"] = err }
          return item
        }
        return (true, [
          "id": g.id,
          "name": g.name,
          "workflowMode": g.workflowMode,
          "members": members,
          "messageCount": g.messages.count,
          "lastPreview": "",
          "messages": msgs,
        ], nil)

      case "relay.sendGroup":
        guard let gid = params["groupId"] as? String else { return (false, nil, "Missing groupId") }
        let text = ((params["text"] as? String) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return (false, nil, "Message cannot be empty") }
        _ = try await sendGroupMessage(groupId: gid, content: text, targetMembers: nil, autoChannels: nil)
        return (true, ["ok": true], nil)

      case "relay.mobileMirror":
        guard let accId = params["accountId"] as? String,
              store.accounts.contains(where: { $0.id == accId }) else {
          return (false, nil, "Account not found")
        }
        let action = ((params["action"] as? String) ?? "refresh").lowercased()
        let entry = try await ensureMobileMirrorView(accId)
        let mw = Double(entry.webView.bounds.width)
        let mh = Double(entry.webView.bounds.height)

        switch action {
        case "openspaces":
          if !entry.openedSpacesOnce {
            let clickRes = (try? await entry.webView.evaluateJavaScript(MuseScripts.mobileWebOpenSpacesTabJs)) as? String ?? "{}"
            let obj = (try? JSONSerialization.jsonObject(with: Data(clickRes.utf8)) as? [String: Any]) ?? [:]
            if (obj["ok"] as? Bool) == true {
              entry.openedSpacesOnce = true
              try? await Task.sleep(nanoseconds: 380_000_000)
            } else {
              try? await Task.sleep(nanoseconds: 450_000_000)
              let retryRes = (try? await entry.webView.evaluateJavaScript(MuseScripts.mobileWebOpenSpacesTabJs)) as? String ?? "{}"
              let retryObj = (try? JSONSerialization.jsonObject(with: Data(retryRes.utf8)) as? [String: Any]) ?? [:]
              if (retryObj["ok"] as? Bool) == true {
                entry.openedSpacesOnce = true
                try? await Task.sleep(nanoseconds: 380_000_000)
              }
            }
          }
        case "tap":
          let rx = max(0, min(1, (params["rx"] as? NSNumber)?.doubleValue ?? 0.5))
          let ry = max(0, min(1, (params["ry"] as? NSNumber)?.doubleValue ?? 0.5))
          let vx = rx * mw
          let vy = ry * mh
          let tapRaw = (try? await entry.webView.evaluateJavaScript(MuseScripts.buildRelayTapPointJs(x: vx, y: vy))) as? String ?? "{}"
          let tapObj = (try? JSONSerialization.jsonObject(with: Data(tapRaw.utf8)) as? [String: Any]) ?? [:]
          if (tapObj["ok"] as? Bool) != true {
            dispatchNativeWebViewClick(entry.webView, vx: vx, vy: vy)
          }
          try? await Task.sleep(nanoseconds: 260_000_000)
        case "scroll":
          let rx = max(0, min(1, (params["rx"] as? NSNumber)?.doubleValue ?? 0.5))
          let ry = max(0, min(1, (params["ry"] as? NSNumber)?.doubleValue ?? 0.5))
          let dy = (params["deltaY"] as? NSNumber)?.doubleValue ?? 360
          let vx = rx * mw
          let vy = ry * mh
          let scrRaw = (try? await entry.webView.evaluateJavaScript(MuseScripts.buildRelayScrollSpaceJs(x: vx, y: vy, deltaY: dy))) as? String ?? "{}"
          let scrObj = (try? JSONSerialization.jsonObject(with: Data(scrRaw.utf8)) as? [String: Any]) ?? [:]
          if (scrObj["ok"] as? Bool) != true {
            dispatchNativeWebViewScroll(entry.webView, vx: vx, vy: vy, deltaY: dy)
          }
          try? await Task.sleep(nanoseconds: 220_000_000)
        case "back":
          if entry.webView.canGoBack {
            entry.webView.goBack()
            try? await Task.sleep(nanoseconds: 320_000_000)
          } else {
            _ = try? await entry.webView.evaluateJavaScript(MuseScripts.mobileWebOpenSpacesTabJs)
            try? await Task.sleep(nanoseconds: 320_000_000)
          }
        case "reload":
          entry.openedSpacesOnce = false
          entry.webView.reload()
          try? await Task.sleep(nanoseconds: 900_000_000)
          _ = try? await entry.webView.evaluateJavaScript(MuseScripts.mobileWebOpenSpacesTabJs)
          entry.openedSpacesOnce = true
          try? await Task.sleep(nanoseconds: 400_000_000)
        default:
          break
        }

        let lastHash = (params["lastHash"] as? String) ?? ""
        let snap = await captureMobileMirrorFrame(entry.webView)
        let title = (entry.webView.title ?? "Muse Spaces").replacingOccurrences(of: " - Muse", with: "").trimmingCharacters(in: .whitespacesAndNewlines)
        var data: [String: Any] = [
          "accountId": accId,
          "title": title.isEmpty ? "Muse Spaces" : title,
          "url": entry.webView.url?.absoluteString ?? "https://muse.ai/",
          "width": Int(mw),
          "height": Int(mh),
        ]
        if let snap {
          data["frameHash"] = snap.hash
          if action == "refresh" && !lastHash.isEmpty && lastHash == snap.hash {
            data["unchanged"] = true
          } else {
            data["snapshotDataUrl"] = snap.dataUrl
          }
        }
        return (true, data, nil)

      case "relay.refreshQuota":
        for acc in store.accounts where warmPool[acc.id] != nil {
          await probeAccountView(acc.id, forceQuota: true)
        }
        return (true, ["ok": true], nil)

      default:
        return (false, nil, "Unknown Relay command: \(method)")
      }
    } catch {
      return (false, nil, error.localizedDescription)
    }
  }
}
