import AppKit
import CryptoKit
import Foundation

private let GITHUB_LATEST_RELEASE_URL = "https://api.github.com/repos/wisnurafi/muse-switcher/releases/latest"

func cleanVersionString(_ raw: String) -> String {
  var s = raw.trimmingCharacters(in: .whitespacesAndNewlines)
  if s.hasPrefix("v") || s.hasPrefix("V") { s.removeFirst() }
  return s
}

func compareSemver(_ a: String, _ b: String) -> Int {
  let pa = cleanVersionString(a).split(separator: "-").first.map(String.init) ?? "0"
  let pb = cleanVersionString(b).split(separator: "-").first.map(String.init) ?? "0"
  let ca = pa.split(separator: ".").map { Int($0) ?? 0 }
  let cb = pb.split(separator: ".").map { Int($0) ?? 0 }
  let n = max(ca.count, cb.count)
  for i in 0..<n {
    let va = i < ca.count ? ca[i] : 0
    let vb = i < cb.count ? cb[i] : 0
    if va != vb { return va < vb ? -1 : 1 }
  }
  return 0
}

// MARK: - Validasi aset rilis (fail-closed, setara validator Rust Batch 1)
//
// Satu-satunya aset macOS yang boleh diunduh/dipasang otomatis adalah
// `Muse-Switcher-<versi>-macOS-universal.zip` dari repo
// `wisnurafi/muse-switcher`, tag persis `v<versi>`, URL unduhan persis
// path rilis repo itu, ukuran positif, dan digest `sha256:<64 hex>`
// dari GitHub API. Tidak ada fallback ZIP/DMG nama lain: aset yang
// tidak lolos validasi tidak pernah diekspos sebagai downloadUrl, dan
// byte hasil unduhan diverifikasi ukuran + SHA-256-nya sebelum
// diekstrak. Digest hanya sekuat API + TLS; tanda tangan minisign
// menyusul batch berikutnya (keputusan Wisnu).

private struct ValidatedMacAsset {
  let name: String
  let size: Int64
  let sha256Hex: String
  let downloadUrl: String
  let latestVersion: String
}

// Aset tervalidasi terakhir dari fetchLatestGithubRelease. Digest
// tinggal di sini, tidak masuk UpdateState/renderer.
// downloadAndPrepareAutoUpdate menolak URL yang tidak persis cocok
// dengan entri ini (fail-closed bila state basi/tidak dikenal).
private let validatedMacAssetLock = NSLock()
private var validatedMacAsset: ValidatedMacAsset?

private func storeValidatedMacAsset(_ asset: ValidatedMacAsset?) {
  validatedMacAssetLock.lock()
  validatedMacAsset = asset
  validatedMacAssetLock.unlock()
}

private func currentValidatedMacAsset() -> ValidatedMacAsset? {
  validatedMacAssetLock.lock()
  defer { validatedMacAssetLock.unlock() }
  return validatedMacAsset
}

/// Parse semver numerik ketat `x.y.z`: tiga komponen digit tanpa
/// leading zero, tanpa prefix `v`, prerelease, atau metadata.
private func parseSemverStrict(_ s: String) -> [Int]? {
  let parts = s.split(separator: ".", omittingEmptySubsequences: false)
  guard parts.count == 3 else { return nil }
  var nums: [Int] = []
  for part in parts {
    guard !part.isEmpty,
          part.allSatisfy({ $0.isASCII && $0.isNumber }),
          part.count == 1 || !part.hasPrefix("0"),
          let n = Int(part) else { return nil }
    nums.append(n)
  }
  return nums
}

/// -1/0/1 bila kedua versi semver ketat; nil bila salah satu malformed.
private func compareSemverStrict(_ a: String, _ b: String) -> Int? {
  guard let pa = parseSemverStrict(a), let pb = parseSemverStrict(b) else {
    return nil
  }
  for i in 0..<3 where pa[i] != pb[i] {
    return pa[i] < pb[i] ? -1 : 1
  }
  return 0
}

/// Validasi satu aset dari payload GitHub API. Mengembalikan aset
/// tervalidasi hanya bila nama persis pola universal.zip untuk
/// `latestVersion`, ukuran positif, digest `sha256:<64 hex>`, dan URL
/// unduhan persis `https://github.com/wisnurafi/muse-switcher/
/// releases/download/v<versi>/<nama>` tanpa userinfo/port asing/
/// query/fragment. Selain itu nil (fail-closed, tanpa fallback).
private func validateMacReleaseAsset(
  _ asset: [String: Any],
  latestVersion: String
) -> ValidatedMacAsset? {
  let expectedName = "Muse-Switcher-\(latestVersion)-macOS-universal.zip"
  guard (asset["name"] as? String) == expectedName else { return nil }

  let size: Int64?
  if let sz = asset["size"] as? Int64 { size = sz }
  else if let sz = asset["size"] as? Int { size = Int64(sz) }
  else if let sz = asset["size"] as? NSNumber { size = sz.int64Value }
  else { size = nil }
  guard let size, size > 0 else { return nil }

  guard let digest = asset["digest"] as? String,
        digest.hasPrefix("sha256:") else { return nil }
  let hex = String(digest.dropFirst("sha256:".count)).lowercased()
  guard hex.count == 64,
        hex.allSatisfy({ $0.isASCII && $0.isHexDigit }) else { return nil }

  let expectedUrl = "https://github.com/wisnurafi/muse-switcher/releases/download/v\(latestVersion)/\(expectedName)"
  guard let downloadUrl = asset["browser_download_url"] as? String,
        downloadUrl == expectedUrl,
        let url = URL(string: downloadUrl),
        url.scheme == "https",
        url.host == "github.com",
        url.user == nil,
        url.password == nil,
        url.port == nil || url.port == 443,
        url.query == nil,
        url.fragment == nil,
        url.path == "/wisnurafi/muse-switcher/releases/download/v\(latestVersion)/\(expectedName)"
  else { return nil }

  return ValidatedMacAsset(
    name: expectedName,
    size: size,
    sha256Hex: hex,
    downloadUrl: downloadUrl,
    latestVersion: latestVersion
  )
}

/// SHA-256 file sebagai 64 hex lowercase, dibaca streaming.
private func sha256HexOfFile(at fileUrl: URL) throws -> String {
  let fh = try FileHandle(forReadingFrom: fileUrl)
  defer { try? fh.close() }
  var hasher = SHA256()
  while true {
    let chunk = try fh.read(upToCount: 64 * 1024) ?? Data()
    if chunk.isEmpty { break }
    hasher.update(data: chunk)
  }
  return hasher.finalize().map { String(format: "%02x", $0) }.joined()
}

/// Bandingkan dua SHA-256 hex tanpa early exit pada isi.
private func sha256HexEqual(_ a: String, _ b: String) -> Bool {
  let aa = Array(a.lowercased().utf8)
  let bb = Array(b.lowercased().utf8)
  guard aa.count == 64, bb.count == 64 else { return false }
  var diff: UInt8 = 0
  for i in 0..<64 { diff |= aa[i] ^ bb[i] }
  return diff == 0
}

private func makeUpdaterSession(timeout: TimeInterval) -> URLSession {
  let cfg = URLSessionConfiguration.ephemeral
  cfg.timeoutIntervalForRequest = timeout
  cfg.timeoutIntervalForResource = max(timeout, 180)
  cfg.requestCachePolicy = .reloadIgnoringLocalCacheData
  cfg.urlCache = nil
  return URLSession(configuration: cfg)
}

private func curlFetchData(url: String, headers: [String: String], timeoutSec: Int = 20) throws -> Data {
  let proc = Process()
  proc.executableURL = URL(fileURLWithPath: "/usr/bin/curl")
  var args = ["-fsSL", "--http1.1", "--retry", "2", "--retry-delay", "1", "--connect-timeout", "\(timeoutSec)", "--max-time", "\(timeoutSec + 15)"]
  for (k, v) in headers {
    args.append("-H")
    args.append("\(k): \(v)")
  }
  args.append(url)
  proc.arguments = args
  let outPipe = Pipe()
  let errPipe = Pipe()
  proc.standardOutput = outPipe
  proc.standardError = errPipe
  try proc.run()
  let data = outPipe.fileHandleForReading.readDataToEndOfFile()
  let errData = errPipe.fileHandleForReading.readDataToEndOfFile()
  proc.waitUntilExit()
  guard proc.terminationStatus == 0 else {
    let errTxt = String(data: errData, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
    throw AppError(errTxt.isEmpty ? "curl request failed (exit code \(proc.terminationStatus))" : errTxt)
  }
  return data
}

func fetchLatestGithubRelease(currentVersion: String) async -> UpdateState {
  storeValidatedMacAsset(nil)
  var state = UpdateState.initial(currentVersion: currentVersion)
  state.checkedAtMs = nowMs()

  guard let url = URL(string: GITHUB_LATEST_RELEASE_URL) else {
    state.status = "error"
    state.message = "Invalid update URL"
    return state
  }

  var req = URLRequest(url: url, timeoutInterval: 15)
  req.setValue("application/vnd.github+json", forHTTPHeaderField: "Accept")
  req.setValue("MuseSwitcher/\(currentVersion)", forHTTPHeaderField: "User-Agent")

  var releaseData: Data?
  var lastErrMsg: String?

  let session = makeUpdaterSession(timeout: 15)
  defer { session.invalidateAndCancel() }
  for attempt in 1...2 {
    do {
      let (data, resp) = try await session.data(for: req)
      let code = (resp as? HTTPURLResponse)?.statusCode ?? 0
      if (200..<300).contains(code) {
        releaseData = data
        break
      }
      lastErrMsg = code == 404 ? "No releases have been published for this repo yet" : "Failed to check for updates (HTTP \(code))"
      if code == 404 { break }
    } catch {
      lastErrMsg = error.localizedDescription
    }
    if attempt < 2 {
      try? await Task.sleep(nanoseconds: 500_000_000)
    }
  }

  if releaseData == nil {
    do {
      releaseData = try await Task.detached(priority: .utility) {
        try curlFetchData(
          url: GITHUB_LATEST_RELEASE_URL,
          headers: [
            "Accept": "application/vnd.github+json",
            "User-Agent": "MuseSwitcher/\(currentVersion)",
          ],
          timeoutSec: 15
        )
      }.value
    } catch {
      if lastErrMsg == nil { lastErrMsg = error.localizedDescription }
    }
  }

  guard let data = releaseData else {
    state.status = "error"
    state.message = "Network error while checking for updates: \(lastErrMsg ?? "Unknown error")"
    return state
  }

  do {
    guard let obj = try JSONSerialization.jsonObject(with: data) as? [String: Any],
          let tagName = obj["tag_name"] as? String else {
      state.status = "error"
      state.message = "Could not parse release data"
      return state
    }

    // Tag wajib persis v<semver ketat>; selain itu fail-closed.
    guard tagName.hasPrefix("v"),
          parseSemverStrict(String(tagName.dropFirst())) != nil else {
      state.status = "error"
      state.message = "Unrecognized release version format"
      return state
    }
    let latest = String(tagName.dropFirst())
    let releaseTitle = (obj["name"] as? String) ?? tagName
    let releaseNotes = (obj["body"] as? String) ?? ""
    // html_url hanya diterima bila persis halaman tag repo ini.
    let expectedReleaseUrl = "https://github.com/wisnurafi/muse-switcher/releases/tag/v\(latest)"
    let releaseUrl = (obj["html_url"] as? String) == expectedReleaseUrl
      ? expectedReleaseUrl
      : "https://github.com/wisnurafi/muse-switcher/releases"
    let publishedAt = obj["published_at"] as? String

    // Anti-downgrade semver ketat: versi sama/lebih lama/malformed
    // bukan pembaruan dan tidak menawarkan aset apa pun.
    let hasUpdate = compareSemverStrict(latest, currentVersion) == 1

    var validated: ValidatedMacAsset? = nil
    if hasUpdate, let assets = obj["assets"] as? [[String: Any]] {
      // Picker persis satu nama; tidak ada fallback ZIP/DMG lain.
      for asset in assets {
        if let v = validateMacReleaseAsset(asset, latestVersion: latest) {
          validated = v
          break
        }
      }
    }
    storeValidatedMacAsset(validated)

    state.latestVersion = latest
    state.hasUpdate = hasUpdate
    state.releaseTitle = releaseTitle
    state.releaseNotes = releaseNotes
    state.releaseUrl = releaseUrl
    // Hanya aset tervalidasi yang diekspos; selain itu nil
    // (fail-closed: renderer menampilkan aset tidak tersedia).
    state.downloadUrl = validated?.downloadUrl
    state.assetName = validated?.name
    state.assetSize = validated?.size
    state.publishedAt = publishedAt
    state.status = hasUpdate ? "available" : "up_to_date"
    if hasUpdate && validated == nil {
      state.message = "New version available: v\(latest), but the macOS package could not be verified. Click \"Go to GitHub\" to install it manually"
    } else {
      state.message = hasUpdate ? "New version available: v\(latest)" : "You are on the latest version (v\(currentVersion))"
    }
    return state
  } catch {
    state.status = "error"
    state.message = "Failed to parse update info: \(error.localizedDescription)"
    return state
  }
}

private func downloadViaURLSession(
  url: URL,
  zipFile: URL,
  expectedSize: Int64?,
  currentVersion: String,
  onProgress: @escaping @Sendable (String, Double, String) -> Void
) async throws -> Int64 {
  let session = makeUpdaterSession(timeout: 45)
  defer { session.invalidateAndCancel() }
  var req = URLRequest(url: url, timeoutInterval: 180)
  req.setValue("MuseSwitcher/\(currentVersion)", forHTTPHeaderField: "User-Agent")

  let (bytes, resp) = try await session.bytes(for: req)
  let code = (resp as? HTTPURLResponse)?.statusCode ?? 0
  guard (200..<300).contains(code) else {
    throw AppError("Failed to download the update package (HTTP \(code))")
  }

  let totalBytes = max(expectedSize ?? 0, resp.expectedContentLength)
  try? FileManager.default.removeItem(at: zipFile)
  FileManager.default.createFile(atPath: zipFile.path, contents: nil)
  let fh = try FileHandle(forWritingTo: zipFile)
  var received: Int64 = 0
  var chunk = Data()
  chunk.reserveCapacity(65536)
  var lastEmitMs = nowMs()

  do {
    for try await byte in bytes {
      chunk.append(byte)
      if chunk.count >= 65536 {
        try fh.write(contentsOf: chunk)
        received += Int64(chunk.count)
        chunk.removeAll(keepingCapacity: true)
        let now = nowMs()
        if now - lastEmitMs > 180 {
          lastEmitMs = now
          let frac = totalBytes > 0 ? min(0.82, Double(received) / Double(totalBytes) * 0.82) : 0.4
          let mb = String(format: "%.1f MB", Double(received) / 1_048_576.0)
          onProgress("downloading", frac, "Downloading update package (\(mb))…")
        }
      }
    }
    if !chunk.isEmpty {
      try fh.write(contentsOf: chunk)
      received += Int64(chunk.count)
    }
    try fh.close()
  } catch {
    try? fh.close()
    throw error
  }
  return received
}

private func downloadViaCurlFallback(
  downloadUrl: String,
  zipFile: URL,
  expectedSize: Int64?,
  currentVersion: String,
  onProgress: @escaping @Sendable (String, Double, String) -> Void
) async throws -> Int64 {
  try? FileManager.default.removeItem(at: zipFile)
  let totalBytes = expectedSize ?? 0
  return try await Task.detached(priority: .userInitiated) {
    let proc = Process()
    proc.executableURL = URL(fileURLWithPath: "/usr/bin/curl")
    proc.arguments = [
      "-fL",
      "--http1.1",
      "--retry", "3",
      "--retry-delay", "1",
      "--connect-timeout", "20",
      "--max-time", "240",
      "-A", "MuseSwitcher/\(currentVersion)",
      "-o", zipFile.path,
      downloadUrl,
    ]
    let errPipe = Pipe()
    proc.standardOutput = FileHandle.nullDevice
    proc.standardError = errPipe
    try proc.run()

    while proc.isRunning {
      try? await Task.sleep(nanoseconds: 220_000_000)
      if let attrs = try? FileManager.default.attributesOfItem(atPath: zipFile.path),
         let sz = (attrs[.size] as? NSNumber)?.int64Value, sz > 0 {
        let frac = totalBytes > 0 ? min(0.82, Double(sz) / Double(totalBytes) * 0.82) : 0.45
        let mb = String(format: "%.1f MB", Double(sz) / 1_048_576.0)
        onProgress("downloading", frac, "Downloading update package via compatibility channel (\(mb))…")
      }
    }
    proc.waitUntilExit()
    let errData = errPipe.fileHandleForReading.readDataToEndOfFile()
    guard proc.terminationStatus == 0 else {
      let errTxt = String(data: errData, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
      let lastLine = errTxt.split(whereSeparator: \.isNewline).last.map(String.init) ?? ""
      throw AppError(lastLine.isEmpty ? "Compatibility channel download failed (exit code \(proc.terminationStatus))" : "Compatibility channel download failed: \(lastLine)")
    }
    let attrs = try FileManager.default.attributesOfItem(atPath: zipFile.path)
    return (attrs[.size] as? NSNumber)?.int64Value ?? 0
  }.value
}

func downloadAndPrepareAutoUpdate(
  downloadUrl: String,
  expectedSize: Int64?,
  currentVersion: String,
  onProgress: @escaping @Sendable (String, Double, String) -> Void
) async throws -> (scriptArgs: [String], targetAppPath: String) {
  guard let url = URL(string: downloadUrl) else {
    throw AppError("Invalid download URL")
  }
  // Re-validasi fail-closed: hanya aset yang lolos
  // validateMacReleaseAsset pada fetch terakhir yang boleh diunduh.
  // URL/ukuran yang tidak persis cocok, atau versi tujuan yang tidak
  // lebih baru dari versi berjalan (anti-downgrade), selalu batal —
  // tidak ada fallback ZIP apa pun.
  guard let validated = currentValidatedMacAsset(),
        validated.downloadUrl == downloadUrl,
        expectedSize == validated.size,
        compareSemverStrict(validated.latestVersion, currentVersion) == 1
  else {
    throw AppError("Update package could not be verified. Check for updates again, or click \"Go to GitHub\" to install it manually")
  }

  let workDir = FileManager.default.temporaryDirectory
    .appendingPathComponent("muse-switcher-update-\(UUID().uuidString.prefix(8))", isDirectory: true)
  try FileManager.default.createDirectory(at: workDir, withIntermediateDirectories: true)
  let zipFile = workDir.appendingPathComponent("update.zip")
  let extractDir = workDir.appendingPathComponent("extracted", isDirectory: true)
  try FileManager.default.createDirectory(at: extractDir, withIntermediateDirectories: true)

  onProgress("downloading", 0.05, "Connecting to GitHub to download the update…")

  var downloadedBytes: Int64 = 0
  var lastDownloadErr: Error?

  for attempt in 1...2 {
    do {
      if attempt > 1 {
        onProgress("downloading", 0.08, "Network unstable, retrying download (attempt \(attempt))…")
      }
      let sz = try await downloadViaURLSession(
        url: url,
        zipFile: zipFile,
        expectedSize: expectedSize,
        currentVersion: currentVersion,
        onProgress: onProgress
      )
      if sz == validated.size {
        downloadedBytes = sz
        break
      }
      lastDownloadErr = AppError("Downloaded file size mismatch (\(sz) of \(validated.size) bytes)")
    } catch {
      lastDownloadErr = error
      try? await Task.sleep(nanoseconds: 700_000_000)
    }
  }

  // Fallback to macOS /usr/bin/curl (--http1.1 + auto-retry) when URLSession hits proxy/TLS issues
  if downloadedBytes != validated.size {
    onProgress("downloading", 0.12, "TLS direct connection unstable, switching to HTTP/1.1 compatibility channel…")
    do {
      let sz = try await downloadViaCurlFallback(
        downloadUrl: downloadUrl,
        zipFile: zipFile,
        expectedSize: expectedSize,
        currentVersion: currentVersion,
        onProgress: onProgress
      )
      if sz == validated.size {
        downloadedBytes = sz
      } else {
        throw AppError("Compatibility channel download size mismatch (\(sz) of \(validated.size) bytes)")
      }
    } catch {
      try? FileManager.default.removeItem(at: workDir)
      let firstMsg = lastDownloadErr?.localizedDescription ?? ""
      let msg = firstMsg.isEmpty ? error.localizedDescription : "\(firstMsg) (compatibility channel: \(error.localizedDescription))"
      throw AppError(msg)
    }
  }

  // Verifikasi digest byte hasil unduhan sebelum ekstrak/ganti app.
  onProgress("installing", 0.84, "Verifying update package…")
  let actualSha256: String
  do {
    actualSha256 = try sha256HexOfFile(at: zipFile)
  } catch {
    try? FileManager.default.removeItem(at: workDir)
    throw AppError("Update package verification failed: could not read the downloaded file")
  }
  guard downloadedBytes == validated.size,
        sha256HexEqual(actualSha256, validated.sha256Hex) else {
    try? FileManager.default.removeItem(at: workDir)
    throw AppError("Update package verification failed: digest mismatch. The update was cancelled")
  }

  onProgress("installing", 0.86, "Extracting update package…")
  let ditto = Process()
  ditto.executableURL = URL(fileURLWithPath: "/usr/bin/ditto")
  ditto.arguments = ["-xk", zipFile.path, extractDir.path]
  try ditto.run()
  ditto.waitUntilExit()
  guard ditto.terminationStatus == 0 else {
    try? FileManager.default.removeItem(at: workDir)
    throw AppError("Failed to extract the update package (exit code \(ditto.terminationStatus))")
  }

  let items = (try? FileManager.default.contentsOfDirectory(at: extractDir, includingPropertiesForKeys: nil)) ?? []
  guard let newApp = items.first(where: { $0.pathExtension == "app" }) else {
    try? FileManager.default.removeItem(at: workDir)
    throw AppError("No .app found in the update package")
  }

  let binPath = newApp.appendingPathComponent("Contents/MacOS/MuseSwitcher").path
  guard FileManager.default.isExecutableFile(atPath: binPath) else {
    try? FileManager.default.removeItem(at: workDir)
    throw AppError("Update package verification failed: missing executable")
  }

  let xattrProc = Process()
  xattrProc.executableURL = URL(fileURLWithPath: "/usr/bin/xattr")
  xattrProc.arguments = ["-dr", "com.apple.quarantine", newApp.path]
  try? xattrProc.run()
  xattrProc.waitUntilExit()

  let currentBundle = Bundle.main.bundleURL
  let currentPath = currentBundle.path
  let currentParent = currentBundle.deletingLastPathComponent().path
  let targetAppPath: String
  if currentPath.hasSuffix(".app") && !currentPath.hasPrefix("/Volumes/") && FileManager.default.isWritableFile(atPath: currentParent) {
    targetAppPath = currentPath
  } else if FileManager.default.isWritableFile(atPath: "/Applications") {
    targetAppPath = "/Applications/Muse Switcher.app"
  } else {
    try? FileManager.default.removeItem(at: workDir)
    throw AppError("No write permission for the current directory. Click \"Go to GitHub\" to install manually by overwriting it")
  }

  onProgress("installing", 0.96, "Update verified. Replacing and restarting automatically…")
  let pid = "\(ProcessInfo.processInfo.processIdentifier)"
  return (scriptArgs: [pid, newApp.path, targetAppPath, workDir.path], targetAppPath: targetAppPath)
}

func spawnSwapAndRelaunchHelper(scriptArgs: [String]) throws {
  let innerScript = """
  PID="$1"
  NEW_APP="$2"
  TARGET_APP="$3"
  WORK_DIR="$4"
  echo "[updater] start pid=$PID target=$TARGET_APP"
  for _ in $(seq 1 120); do
    if ! kill -0 "$PID" 2>/dev/null; then break; fi
    sleep 0.15
  done
  sleep 0.25
  BACKUP="${TARGET_APP}.old.$$"
  if [ -e "$TARGET_APP" ]; then
    mv "$TARGET_APP" "$BACKUP" || { echo "[updater] mv target->backup failed"; exit 1; }
  fi
  if mv "$NEW_APP" "$TARGET_APP"; then
    rm -rf "$BACKUP"
  else
    echo "[updater] mv new->target failed, restoring"
    if [ -e "$BACKUP" ]; then mv "$BACKUP" "$TARGET_APP"; fi
    exit 1
  fi
  /usr/bin/xattr -dr com.apple.quarantine "$TARGET_APP" 2>/dev/null || true
  rm -rf "$WORK_DIR"
  sleep 0.35
  /usr/bin/open -n "$TARGET_APP" || /usr/bin/open "$TARGET_APP"
  echo "[updater] relaunched $TARGET_APP"
  """
  let helperScript = URL(fileURLWithPath: NSTemporaryDirectory())
    .appendingPathComponent("muse-updater-\(UUID().uuidString.prefix(8)).sh")
  try innerScript.write(to: helperScript, atomically: true, encoding: .utf8)
  try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: helperScript.path)

  // Launch truly detached via nohup so parent app termination never interrupts the swap/relaunch
  let launcher = Process()
  launcher.executableURL = URL(fileURLWithPath: "/bin/sh")
  launcher.arguments = [
    "-c",
    "nohup /bin/sh \"$1\" \"$2\" \"$3\" \"$4\" \"$5\" </dev/null >/tmp/muse-switcher-updater.log 2>&1 &",
    "muse-updater-launcher",
    helperScript.path,
  ] + scriptArgs
  launcher.standardInput = FileHandle.nullDevice
  launcher.standardOutput = FileHandle.nullDevice
  launcher.standardError = FileHandle.nullDevice
  try launcher.run()
  launcher.waitUntilExit()
}
