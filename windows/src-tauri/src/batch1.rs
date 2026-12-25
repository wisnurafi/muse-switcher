//! Logika murni Batch 1: navigasi tiga zona, UUID/profile, validasi aset
//! updater, blocked navigation, izin unix, dan temp privat updater.
//!
//! Modul ini sengaja tidak menyentuh Tauri/UI. Caller bertanggung jawab
//! memasang hasil klasifikasi/validasi ini ke webview dan proses updater.

use std::cmp::Ordering;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use sha2::{Digest, Sha256};
use url::Url;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// 1. Navigasi tiga zona exact-host
// ---------------------------------------------------------------------------

/// Zona navigasi webview berdasarkan host persis (exact-host).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NavZone {
    /// `https://muse.ai` persis: boleh di webview dan boleh eval.
    Muse,
    /// `https://auth.muse.ai` persis: boleh di webview, eval dilarang.
    Auth,
    /// http/https host lain tanpa userinfo: buka di browser eksternal saja.
    External,
    /// Skema/host/bentuk URL berbahaya atau tidak dikenal: tolak total.
    Blocked,
}

/// Host ternormalisasi: lowercase dan satu trailing dot dibuang.
/// `None` bila URL tidak punya host atau host kosong setelah normalisasi.
fn normalized_host(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    let host = host.to_ascii_lowercase();
    let host = host.strip_suffix('.').unwrap_or(&host);
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

/// True bila URL membawa userinfo (username non-kosong atau password ada).
fn has_userinfo(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

/// Klasifikasikan URL ke zona navigasi dengan exact-host match saja.
///
/// `muse.ai`/`auth.muse.ai` hanya diakui lewat https, tanpa userinfo,
/// port `None`/443; penyimpangan apa pun pada host persis itu (http,
/// userinfo, port non-443) adalah [`NavZone::Blocked`], bukan External,
/// supaya downgrade/penyamaran tidak lolos ke browser eksternal sebagai
/// seolah-olah situs resmi. Host lain http/https tanpa userinfo adalah
/// [`NavZone::External`] — termasuk `evil-muse.ai`, `muse.ai.evil.com`,
/// dan `sub.muse.ai`. Skema selain http/https, userinfo di host mana pun,
/// dan host kosong adalah [`NavZone::Blocked`].
pub fn classify_navigation(url: &Url) -> NavZone {
    let scheme = url.scheme();
    if scheme != "https" && scheme != "http" {
        return NavZone::Blocked;
    }
    let host = match normalized_host(url) {
        Some(host) => host,
        None => return NavZone::Blocked,
    };
    if has_userinfo(url) {
        return NavZone::Blocked;
    }
    if host == "muse.ai" || host == "auth.muse.ai" {
        if scheme != "https" || !matches!(url.port(), None | Some(443)) {
            return NavZone::Blocked;
        }
        if host == "muse.ai" {
            NavZone::Muse
        } else {
            NavZone::Auth
        }
    } else {
        NavZone::External
    }
}

/// True bila URL boleh dimuat di dalam webview (zona Muse dan Auth).
pub fn navigation_allowed_in_webview(url: &Url) -> bool {
    matches!(
        classify_navigation(url),
        NavZone::Muse | NavZone::Auth
    )
}

/// True bila eval JS boleh dijalankan pada URL ini (zona Muse saja).
/// Zona Auth sengaja dilarang: halaman login tidak boleh di-eval.
pub fn eval_allowed(url: &Url) -> bool {
    classify_navigation(url) == NavZone::Muse
}

/// Bungkus JS dengan guard runtime exact-host sebelum JS berjalan.
///
/// Hasilnya IIFE: bila `location` bukan `https://muse.ai` persis,
/// fungsi langsung `return` dan JS tidak dijalankan. Pembungkus IIFE
/// membuat `return` di dalam JS maupun JS berbentuk expression/statement
/// sama-sama aman; nilai hasil JS tidak diteruskan ke caller.
/// Seperti [`eval_guard_js`] tapi meneruskan nilai hasil JS, untuk
/// jalur eval yang membaca hasil (probe/send/attach/inject). `js`
/// harus berupa expression (IIFE termasuk).
pub fn eval_guard_value_js(js: &str) -> String {
    format!(
        "(function(){{\nif(location.protocol!=='https:'||location.hostname!=='muse.ai'){{return;}}\nreturn (\n{js}\n);\n}})();"
    )
}

pub fn eval_guard_js(js: &str) -> String {
    format!(
        "(function(){{\nif(location.protocol!=='https:'||location.hostname!=='muse.ai'){{return;}}\n{js}\n}})();"
    )
}

// ---------------------------------------------------------------------------
// 2. UUID + profile path
// ---------------------------------------------------------------------------

/// Parse UUID akun secara ketat: hanya bentuk canonical hyphenated
/// 8-4-4-4-12 hex. Bentuk simple (32 hex), braced `{...}`, urn, spasi,
/// dan separator path ditolak. Huruf besar diterima karena normalisasi
/// lowercase-nya harus sama persis dengan `Uuid::to_string()`.
pub fn parse_account_uuid(id: &str) -> Option<Uuid> {
    let bytes = id.as_bytes();
    if bytes.len() != 36 {
        return None;
    }
    for (i, &b) in bytes.iter().enumerate() {
        let ok = match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        };
        if !ok {
            return None;
        }
    }
    let uuid = Uuid::parse_str(id).ok()?;
    if id.to_ascii_lowercase() != uuid.to_string() {
        return None;
    }
    Some(uuid)
}

/// Path direktori profile akun: `<user_data_dir>/profiles/<uuid-lowercase>`.
///
/// UUID divalidasi ketat dulu, jadi `../`, path absolut, separator, dan
/// NUL tidak pernah sampai ke filesystem. Direktori `profiles` TIDAK
/// dibuat di sini: bila belum ada, fungsi ini error (caller yang membuat
/// struktur user-data). Bila target sudah ada, hasil canonicalize-nya
/// wajib ber-parent persis canonical `profiles`, bernama persis UUID,
/// dan berupa direktori — symlink yang menunjuk keluar ditolak.
pub fn profile_dir_under(user_data_dir: &Path, id: &str) -> Result<PathBuf, String> {
    let uuid = parse_account_uuid(id)
        .ok_or_else(|| "id akun bukan UUID canonical".to_string())?;
    let uuid_str = uuid.to_string();
    let profiles = user_data_dir.join("profiles");
    let canonical_profiles = fs::canonicalize(&profiles).map_err(|e| {
        format!("direktori profiles tidak bisa di-canonicalize: {e}")
    })?;
    if !canonical_profiles.is_dir() {
        return Err("profiles bukan direktori".to_string());
    }
    let target = canonical_profiles.join(&uuid_str);
    match fs::symlink_metadata(&target) {
        Ok(_) => {
            // Target ada (termasuk symlink): wajib resolve ke tempat persis.
            let canonical_target = fs::canonicalize(&target).map_err(|e| {
                format!("direktori profile tidak bisa di-canonicalize: {e}")
            })?;
            if canonical_target.parent() != Some(canonical_profiles.as_path()) {
                return Err("direktori profile resolve ke luar profiles".to_string());
            }
            if canonical_target.file_name()
                != Some(std::ffi::OsStr::new(uuid_str.as_str()))
            {
                return Err("nama direktori profile bukan UUID akun".to_string());
            }
            if !canonical_target.is_dir() {
                return Err("path profile ada tapi bukan direktori".to_string());
            }
            Ok(canonical_target)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(target),
        Err(e) => Err(format!("gagal memeriksa direktori profile: {e}")),
    }
}

// ---------------------------------------------------------------------------
// 3. Updater validation murni
// ---------------------------------------------------------------------------

/// Metadata satu aset rilis GitHub, sebagaimana dilaporkan API.
#[derive(Clone, Debug, PartialEq)]
pub struct ReleaseAssetMeta {
    /// Nama file aset, mis. `Muse-Switcher-2.2.0-Linux-x86_64.AppImage`.
    pub name: String,
    /// Ukuran aset dalam byte sebagaimana dilaporkan API (bisa negatif
    /// bila data rusak; validasi menolaknya).
    pub size: i64,
    /// Digest API berbentuk `sha256:<64 hex>`, bila disediakan GitHub.
    pub digest: Option<String>,
    /// URL unduhan langsung dari API; divalidasi persis sebelum dipakai.
    pub browser_download_url: String,
}

/// Platform target aset rilis. Pola nama aset berbeda per platform dan
/// tidak boleh saling menggantikan: aset platform lain selalu ditolak,
/// bukan dipilih sebagai cadangan.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReleasePlatform {
    /// `Muse-Switcher-<versi>-Linux-<arch>.<ext>`.
    Linux,
    /// `Muse-Switcher-<versi>-Windows-x64-setup.exe` persis.
    Windows,
    /// `Muse-Switcher-<versi>-macOS-universal.dmg` persis.
    MacOs,
}

/// Token arch yang diterima untuk sebuah arch target.
fn arch_tokens<'a>(arch: &'a str) -> Vec<&'a str> {
    match arch {
        "x86_64" => vec!["x64", "x86_64", "amd64"],
        "aarch64" => vec!["aarch64", "arm64"],
        other => vec![other],
    }
}

/// Varian ekstensi yang diterima. `ext` tanpa titik depan; khusus
/// appimage, `AppImage` dan `appimage` sama-sama diterima.
fn ext_variants<'a>(ext: &'a str) -> Vec<&'a str> {
    let ext = ext.strip_prefix('.').unwrap_or(ext);
    if ext.eq_ignore_ascii_case("appimage") {
        vec!["AppImage", "appimage"]
    } else {
        vec![ext]
    }
}

/// Nama file aset Linux yang diharapkan untuk versi/arch/ekstensi ini,
/// berpola `Muse-Switcher-<versi>-Linux-<arch>.<ext>`.
pub fn expected_linux_asset_names(version: &str, arch: &str, ext: &str) -> Vec<String> {
    let mut names = Vec::new();
    for token in arch_tokens(arch) {
        for variant in ext_variants(ext) {
            if variant.is_empty() {
                names.push(format!("Muse-Switcher-{version}-Linux-{token}"));
            } else {
                names.push(format!("Muse-Switcher-{version}-Linux-{token}.{variant}"));
            }
        }
    }
    names
}

/// Nama file aset yang diharapkan untuk platform/versi/arch/ekstensi ini.
///
/// `arch` adalah nilai `std::env::consts::ARCH` mesin saat ini
/// (`x86_64`/`aarch64`), bukan token pada nama aset. Windows hanya
/// menerbitkan aset `x64`; macOS menerbitkan aset `universal` yang
/// berlaku untuk `aarch64` maupun `x86_64` (Mac Intel termasuk).
/// Arch mesin lain (mis. Windows ARM64) menghasilkan daftar kosong:
/// tidak ada aset yang boleh dipilih untuk mesin itu. `ext` tanpa
/// titik depan dan wajib cocok dengan platform (`exe` untuk Windows,
/// `dmg` untuk macOS, format paket untuk Linux).
pub fn expected_release_asset_names(
    version: &str,
    platform: ReleasePlatform,
    arch: &str,
    ext: &str,
) -> Vec<String> {
    match platform {
        ReleasePlatform::Linux => expected_linux_asset_names(version, arch, ext),
        ReleasePlatform::Windows => {
            if arch == "x86_64" && ext == "exe" {
                vec![format!("Muse-Switcher-{version}-Windows-x64-setup.exe")]
            } else {
                Vec::new()
            }
        }
        ReleasePlatform::MacOs => {
            if (arch == "aarch64" || arch == "x86_64") && ext == "dmg" {
                vec![format!("Muse-Switcher-{version}-macOS-universal.dmg")]
            } else {
                Vec::new()
            }
        }
    }
}

/// Cocokkan nama aset dengan pola persis platform ini.
///
/// Sukses mengembalikan `(arch_token, format)` sebagaimana tertulis di
/// nama aset. Nama yang polanya sama persis tetapi token arch-nya
/// untuk arch lain (termasuk nama persis platform ini pada mesin
/// ber-arch lain) adalah [`AssetReject::ArchMismatch`]; penyimpangan
/// lain — versi beda dari tag, suffix salah, prefix/suffix tambahan,
/// aset platform lain — adalah [`AssetReject::NameMismatch`].
fn match_release_asset_name(
    name: &str,
    latest_version: &str,
    platform: ReleasePlatform,
    arch: &str,
    ext: &str,
) -> Result<(String, String), AssetReject> {
    // Token arch pada nama aset: alfanumerik + underscore saja. Token
    // ber-hyphen berarti ada suffix tambahan, bukan token arch lain.
    let arch_token_shaped = |token: &str| {
        !token.is_empty()
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    match platform {
        ReleasePlatform::Linux => {
            for token in arch_tokens(arch) {
                for variant in ext_variants(ext) {
                    let candidate = if variant.is_empty() {
                        format!("Muse-Switcher-{latest_version}-Linux-{token}")
                    } else {
                        format!(
                            "Muse-Switcher-{latest_version}-Linux-{token}.{variant}"
                        )
                    };
                    if name == candidate {
                        return Ok((token.to_string(), variant.to_string()));
                    }
                }
            }
            // Pola sama persis tapi token arch lain => ArchMismatch.
            // Ekstensi dicocokkan sebagai suffix utuh supaya format
            // bertitik (pkg.tar.zst) tidak memotong token arch.
            let prefix = format!("Muse-Switcher-{latest_version}-Linux-");
            if let Some(rest) = name.strip_prefix(&prefix) {
                for variant in ext_variants(ext) {
                    let token = if variant.is_empty() {
                        Some(rest)
                    } else {
                        rest.strip_suffix(&format!(".{variant}"))
                    };
                    if let Some(token) = token {
                        if arch_token_shaped(token) {
                            return Err(AssetReject::ArchMismatch);
                        }
                    }
                }
            }
            Err(AssetReject::NameMismatch)
        }
        ReleasePlatform::Windows => {
            if ext != "exe" {
                return Err(AssetReject::NameMismatch);
            }
            if name == format!("Muse-Switcher-{latest_version}-Windows-x64-setup.exe") {
                if arch == "x86_64" {
                    return Ok(("x64".to_string(), "exe".to_string()));
                }
                return Err(AssetReject::ArchMismatch);
            }
            let prefix = format!("Muse-Switcher-{latest_version}-Windows-");
            if let Some(token) = name
                .strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix("-setup.exe"))
            {
                if arch_token_shaped(token) {
                    return Err(AssetReject::ArchMismatch);
                }
            }
            Err(AssetReject::NameMismatch)
        }
        ReleasePlatform::MacOs => {
            if ext != "dmg" {
                return Err(AssetReject::NameMismatch);
            }
            if name == format!("Muse-Switcher-{latest_version}-macOS-universal.dmg") {
                if arch == "aarch64" || arch == "x86_64" {
                    return Ok(("universal".to_string(), "dmg".to_string()));
                }
                return Err(AssetReject::ArchMismatch);
            }
            let prefix = format!("Muse-Switcher-{latest_version}-macOS-");
            if let Some(token) = name
                .strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(".dmg"))
            {
                if arch_token_shaped(token) {
                    return Err(AssetReject::ArchMismatch);
                }
            }
            Err(AssetReject::NameMismatch)
        }
    }
}

/// Alasan aset rilis ditolak validasi updater.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssetReject {
    /// Digest tidak disediakan API.
    DigestMissing,
    /// Digest ada tapi bukan `sha256:<64 hex>`.
    DigestMalformed,
    /// Ukuran aset tidak positif.
    SizeInvalid,
    /// Nama aset tidak berpola rilis yang diharapkan.
    NameMismatch,
    /// Pola nama benar tapi token arch-nya untuk arch lain.
    ArchMismatch,
    /// Tag/URL unduhan tidak persis rilis repo ini.
    UrlMismatch,
    /// Versi terbaru tidak lebih baru dari versi berjalan, atau versi
    /// tidak berbentuk semver numerik ketat `x.y.z`.
    DowngradeOrSame,
}

impl fmt::Display for AssetReject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self {
            AssetReject::DigestMissing => "digest aset tidak ada",
            AssetReject::DigestMalformed => "digest aset bukan sha256:<64 hex>",
            AssetReject::SizeInvalid => "ukuran aset tidak valid",
            AssetReject::NameMismatch => "nama aset tidak sesuai pola rilis",
            AssetReject::ArchMismatch => "aset untuk arch lain",
            AssetReject::UrlMismatch => "tag/URL unduhan aset tidak sesuai",
            AssetReject::DowngradeOrSame => "versi rilis tidak lebih baru",
        };
        f.write_str(msg)
    }
}

impl std::error::Error for AssetReject {}

/// Aset rilis yang lolos semua validasi dan aman diunduh.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedAsset {
    /// Nama file aset persis seperti di rilis.
    pub name: String,
    /// Ukuran aset dalam byte (terjamin positif).
    pub size: u64,
    /// SHA-256 yang diharapkan, 64 hex lowercase.
    pub sha256_hex: String,
    /// URL unduhan yang sudah divalidasi persis.
    pub download_url: String,
    /// Token arch pada nama aset, mis. `x86_64` atau `amd64`.
    pub arch_token: String,
    /// Ekstensi/format pada nama aset persis, mis. `AppImage`.
    pub format: String,
}

/// Parse semver numerik ketat `x.y.z`: tiga komponen digit tanpa
/// leading zero, tanpa prefix `v`, prerelease, build metadata, atau spasi.
fn parse_semver_strict(s: &str) -> Option<(u64, u64, u64)> {
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let mut nums = [0u64; 3];
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty()
            || !part.bytes().all(|b| b.is_ascii_digit())
            || (part.len() > 1 && part.starts_with('0'))
        {
            return None;
        }
        nums[i] = part.parse().ok()?;
    }
    Some((nums[0], nums[1], nums[2]))
}

/// Bandingkan dua versi semver numerik ketat `x.y.z`.
/// `None` bila salah satu tidak berbentuk ketat (kosong, prerelease, dll).
pub fn compare_semver_strict(a: &str, b: &str) -> Option<Ordering> {
    Some(parse_semver_strict(a)?.cmp(&parse_semver_strict(b)?))
}

/// Validasi satu aset rilis terhadap versi berjalan dan target unduhan.
///
/// Aturan (berlaku semua platform): tag persis `v<latest_version>`;
/// `latest_version` harus semver ketat dan lebih baru dari
/// `current_version` (anti-downgrade); nama aset salah satu
/// [`expected_release_asset_names`] untuk platform+arch mesin ini —
/// Linux `Muse-Switcher-<versi>-Linux-<arch>.<ext>`, Windows
/// `Muse-Switcher-<versi>-Windows-x64-setup.exe` persis, macOS
/// `Muse-Switcher-<versi>-macOS-universal.dmg` persis; ukuran positif;
/// digest wajib ada dan berbentuk `sha256:<64 hex>` (fail-closed:
/// digest hilang/malformed selalu batal, tanpa fallback); URL unduhan
/// wajib https host persis `github.com` tanpa userinfo, port
/// `None`/443, path persis
/// `/wisnurafi/muse-switcher/releases/download/<tag>/<nama-aset>`,
/// tanpa query/fragment. Tag yang tidak cocok dipetakan ke
/// [`AssetReject::UrlMismatch`] karena tag adalah bagian path unduhan.
/// `arch` adalah `std::env::consts::ARCH` mesin saat ini.
pub fn validate_release_asset(
    current_version: &str,
    latest_version: &str,
    tag: &str,
    asset: &ReleaseAssetMeta,
    platform: ReleasePlatform,
    arch: &str,
    ext: &str,
) -> Result<ValidatedAsset, AssetReject> {
    // Versi dan tag dulu: jangan proses aset dari rilis yang tidak lebih baru.
    match compare_semver_strict(latest_version, current_version) {
        Some(Ordering::Greater) => {}
        _ => return Err(AssetReject::DowngradeOrSame),
    }
    if tag != format!("v{latest_version}") {
        return Err(AssetReject::UrlMismatch);
    }

    // Nama aset: cocok persis pola platform+arch mesin ini.
    let (arch_token, format) =
        match_release_asset_name(&asset.name, latest_version, platform, arch, ext)?;

    if asset.size <= 0 {
        return Err(AssetReject::SizeInvalid);
    }

    let digest = asset.digest.as_deref().ok_or(AssetReject::DigestMissing)?;
    let hex = digest
        .strip_prefix("sha256:")
        .ok_or(AssetReject::DigestMalformed)?;
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AssetReject::DigestMalformed);
    }
    let sha256_hex = hex.to_ascii_lowercase();

    let url = Url::parse(&asset.browser_download_url)
        .map_err(|_| AssetReject::UrlMismatch)?;
    let expected_path =
        format!("/wisnurafi/muse-switcher/releases/download/{tag}/{}", asset.name);
    if url.scheme() != "https"
        || url.host_str() != Some("github.com")
        || has_userinfo(&url)
        || !matches!(url.port(), None | Some(443))
        || url.path() != expected_path
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(AssetReject::UrlMismatch);
    }

    Ok(ValidatedAsset {
        name: asset.name.clone(),
        size: asset.size as u64,
        sha256_hex,
        download_url: asset.browser_download_url.clone(),
        arch_token,
        format,
    })
}

/// SHA-256 dari `bytes` sebagai 64 hex lowercase.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest.iter() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Bandingkan dua SHA-256 hex secara constant-time-ish (tanpa early exit
/// pada isi), case-insensitive. Keduanya wajib 64 hex, selain itu false.
pub fn verify_sha256_hex(actual_hex: &str, expected_hex: &str) -> bool {
    let actual = actual_hex.to_ascii_lowercase();
    let expected = expected_hex.to_ascii_lowercase();
    let valid = |s: &str| {
        s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
    };
    if !valid(&actual) || !valid(&expected) {
        return false;
    }
    let a = actual.as_bytes();
    let b = expected.as_bytes();
    let mut diff: u8 = 0;
    for i in 0..64 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// 4. Blocked navigation
// ---------------------------------------------------------------------------

/// Navigasi yang diblokir dari webview, disimpan hanya di memori backend.
///
/// Sengaja TIDAK derive `Serialize`: `url` utuh bisa mengandung token/
/// query sensitif dan tidak boleh bocor ke frontend. `Debug` manual
/// juga menyensor `url`. Frontend hanya menerima id/host/scheme dan
/// meminta buka-eksternal lewat [`validate_open_blocked`].
#[derive(Clone, PartialEq, Eq)]
pub struct BlockedNavigation {
    /// Id acak UUID v4 untuk mencocokkan permintaan buka-eksternal.
    pub id: String,
    /// Host ternormalisasi (lowercase, tanpa trailing dot), atau kosong.
    pub host: String,
    /// Skema URL, mis. `https` atau `javascript`.
    pub scheme: String,
    /// True hanya bila URL zona [`NavZone::External`] (http/https host
    /// lain yang sah). Zona Blocked/Muse/Auth selalu false; flag ini
    /// hanya petunjuk UI, [`validate_open_blocked`] memvalidasi ulang
    /// zona dari URL tersimpan dan tidak percaya flag ini.
    pub can_open_external: bool,
    /// Waktu pemblokiran, epoch milidetik dari caller.
    pub at_ms: i64,
    /// URL utuh, hanya untuk memori backend; jangan diserialisasi/dilog.
    pub url: String,
}

impl fmt::Debug for BlockedNavigation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockedNavigation")
            .field("id", &self.id)
            .field("host", &self.host)
            .field("scheme", &self.scheme)
            .field("can_open_external", &self.can_open_external)
            .field("at_ms", &self.at_ms)
            .field("url", &"<redacted>")
            .finish()
    }
}

/// Catat navigasi terblokir dari URL yang ditolak webview.
///
/// `can_open_external` hanya true untuk zona [`NavZone::External`].
/// URL zona Blocked — userinfo, port non-443/http pada host
/// muse.ai/auth.muse.ai, skema berbahaya, host kosong — tidak
/// pernah boleh dibuka eksternal, dan zona Muse/Auth juga tidak
/// (keduanya memang tempatnya di webview, bukan browser eksternal).
pub fn make_blocked_navigation(url: &Url, at_ms: i64) -> BlockedNavigation {
    let host = normalized_host(url).unwrap_or_default();
    let scheme = url.scheme().to_string();
    let can_open_external = classify_navigation(url) == NavZone::External;
    BlockedNavigation {
        id: Uuid::new_v4().to_string(),
        host,
        scheme,
        can_open_external,
        at_ms,
        url: url.to_string(),
    }
}

/// Validasi permintaan membuka blocked navigation di browser eksternal.
///
/// Id harus persis id catatan terbaru (id basi ditolak), skema wajib
/// http/https persis seperti tercatat, tanpa userinfo, dan host hasil
/// parse ulang wajib sama persis dengan `blocked.host`. Zona URL
/// tersimpan divalidasi ulang dari nol: hanya zona
/// [`NavZone::External`] yang boleh dibuka, jadi URL zona Blocked
/// (atau Muse/Auth) tetap ditolak walau `can_open_external`
/// dimanipulasi jadi true — flag itu tidak dipercaya sebagai izin.
/// Sukses mengembalikan string URL hasil parse ulang yang aman dibuka.
pub fn validate_open_blocked(
    blocked: &BlockedNavigation,
    requested_id: &str,
) -> Result<String, String> {
    if requested_id.is_empty() || requested_id != blocked.id {
        return Err("id navigasi terblokir basi atau tidak dikenal".to_string());
    }
    if !blocked.can_open_external {
        return Err("navigasi ini tidak boleh dibuka eksternal".to_string());
    }
    let url = Url::parse(&blocked.url)
        .map_err(|_| "URL navigasi terblokir tidak bisa di-parse ulang".to_string())?;
    if classify_navigation(&url) != NavZone::External {
        return Err("navigasi ini tidak boleh dibuka eksternal".to_string());
    }
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err("skema navigasi terblokir berbahaya".to_string());
    }
    if url.scheme() != blocked.scheme {
        return Err("skema navigasi terblokir berubah".to_string());
    }
    if has_userinfo(&url) {
        return Err("URL navigasi terblokir mengandung userinfo".to_string());
    }
    match normalized_host(&url) {
        Some(host) if !host.is_empty() && host == blocked.host => Ok(url.to_string()),
        _ => Err("host navigasi terblokir berubah".to_string()),
    }
}

// ---------------------------------------------------------------------------
// 5. Izin unix
// ---------------------------------------------------------------------------

/// chmod helper: unix menerapkan mode, non-unix no-op.
#[cfg(unix)]
fn chmod(path: &Path, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

/// chmod helper: unix menerapkan mode, non-unix no-op.
#[cfg(not(unix))]
fn chmod(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// Pastikan direktori ada (`create_dir_all`) dan privat: mode 0700 di unix.
/// Di non-unix direktori tetap dibuat, bagian izinnya no-op.
pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    chmod(path, 0o700)
}

/// Jadikan file privat: mode 0600 di unix, no-op di non-unix.
/// Di unix file yang tidak ada menghasilkan error.
pub fn set_private_file(path: &Path) -> io::Result<()> {
    chmod(path, 0o600)
}

/// Keraskan izin direktori store + file store + file backup.
///
/// Best-effort: ketiganya selalu dicoba walaupun yang lebih dulu gagal,
/// lalu error pertama yang dikembalikan. File yang belum ada di unix
/// dihitung gagal, jadi caller boleh mengabaikan `Err` untuk backup
/// yang memang belum pernah dibuat.
pub fn harden_store_permissions(
    dir: &Path,
    store_path: &Path,
    bak_path: &Path,
) -> io::Result<()> {
    // Array dievaluasi penuh: ketiga percobaan jalan sebelum loop.
    let results = [
        ensure_private_dir(dir),
        set_private_file(store_path),
        set_private_file(bak_path),
    ];
    let mut first_err: Option<io::Error> = None;
    for result in results {
        if let Err(e) = result {
            if first_err.is_none() {
                first_err = Some(e);
            }
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// 6. Temp privat updater
// ---------------------------------------------------------------------------

/// Buat file temp persis di `path` dengan `create_new` (O_EXCL) dan,
/// di unix, mode 0600 sejak dibuat. File/symlink yang sudah ada gagal.
fn create_temp_file_at(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)
}

/// Buat file temp privat updater di `<data_dir>/update-tmp/`.
///
/// Direktori `update-tmp` dibuat dan di-chmod 0700 (unix). Nama file
/// acak UUID v4 plus `ext` yang disanitasi (hanya `[A-Za-z0-9.]`,
/// titik depan/belakang dibuang, maks 64 karakter), dibuat O_EXCL
/// dengan mode 0600 di unix; tabrakan nama dicoba ulang dengan UUID baru.
///
/// Risiko sisa (Opsi A): ini melindungi dari user lain dan symlink yang
/// ditanam duluan di path file, BUKAN dari proses se-uid — proses dengan
/// uid sama tetap bisa membaca file milik uid itu, menukar direktori
/// `update-tmp`, atau mengintip proses ini. Melawan penyerang se-uid
/// butuh isolasi di luar izin file, jadi risiko itu diterima sadar.
pub fn create_private_temp_file(
    data_dir: &Path,
    ext: &str,
) -> io::Result<(PathBuf, File)> {
    let tmp_dir = data_dir.join("update-tmp");
    ensure_private_dir(&tmp_dir)?;
    let sanitized: String = ext
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.')
        .take(64)
        .collect();
    let sanitized = sanitized.trim_matches('.');
    for _ in 0..16 {
        let name = if sanitized.is_empty() {
            Uuid::new_v4().to_string()
        } else {
            format!("{}.{}", Uuid::new_v4(), sanitized)
        };
        let path = tmp_dir.join(name);
        match create_temp_file_at(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "nama file temp privat selalu bertabrakan",
    ))
}

/// Finalisasi file temp privat: fsync isi file, lalu chmod 0400 (unix)
/// supaya tidak bisa diubah lagi sebelum dieksekusi/dipasang.
/// Path symlink atau bukan file biasa ditolak.
pub fn finalize_private_temp(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path temp privat bukan file biasa",
        ));
    }
    let file = OpenOptions::new().write(true).open(path)?;
    file.sync_all()?;
    drop(file);
    chmod(path, 0o400)
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap_or_else(|e| panic!("URL test tidak valid {s}: {e}"))
    }

    /// Direktori temp unik yang dibersihkan saat drop.
    struct TempGuard(PathBuf);

    impl TempGuard {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("batch1-{label}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).expect("buat temp test");
            TempGuard(path)
        }
    }

    impl Drop for TempGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).expect("metadata").permissions().mode() & 0o777
    }

    // -- Navigasi tiga zona -------------------------------------------------

    #[test]
    fn muse_https_exact_boleh_webview_dan_eval() {
        for s in [
            "https://muse.ai/",
            "https://muse.ai/chat/abc?x=1#frag",
            "https://MUSE.AI/",
            "https://muse.ai./",
            "https://muse.ai:443/",
        ] {
            let u = url(s);
            assert_eq!(classify_navigation(&u), NavZone::Muse, "{s}");
            assert!(navigation_allowed_in_webview(&u), "{s}");
            assert!(eval_allowed(&u), "{s}");
        }
    }

    #[test]
    fn auth_boleh_webview_tapi_eval_ditolak() {
        let u = url("https://auth.muse.ai/login?next=/");
        assert_eq!(classify_navigation(&u), NavZone::Auth);
        assert!(navigation_allowed_in_webview(&u));
        assert!(!eval_allowed(&u));
    }

    #[test]
    fn host_lain_http_https_external() {
        for s in [
            "https://example.com/",
            "http://example.com/path",
            "https://example.com:8443/",
            "http://127.0.0.1:8080/",
        ] {
            let u = url(s);
            assert_eq!(classify_navigation(&u), NavZone::External, "{s}");
            assert!(!navigation_allowed_in_webview(&u), "{s}");
            assert!(!eval_allowed(&u), "{s}");
        }
    }

    #[test]
    fn evil_host_bukan_muse() {
        for s in [
            "https://evil-muse.ai/",
            "https://muse.ai.evil.com/",
            "https://sub.muse.ai/",
            "https://notmuse.ai/",
            "https://auth.muse.ai.evil.com/",
        ] {
            let u = url(s);
            assert_eq!(classify_navigation(&u), NavZone::External, "{s}");
            assert!(!navigation_allowed_in_webview(&u), "{s}");
            assert!(!eval_allowed(&u), "{s}");
        }
    }

    #[test]
    fn userinfo_ditolak_di_semua_zona() {
        for s in [
            "https://user@muse.ai/",
            "https://user:pass@auth.muse.ai/",
            "https://muse.ai@evil.com/",
            "https://user:pass@example.com/",
            "http://user@example.com/",
        ] {
            let u = url(s);
            assert_eq!(classify_navigation(&u), NavZone::Blocked, "{s}");
            assert!(!navigation_allowed_in_webview(&u), "{s}");
            assert!(!eval_allowed(&u), "{s}");
        }
    }

    #[test]
    fn port_non_443_di_zona_muse_auth_blocked() {
        for s in ["https://muse.ai:8443/", "https://auth.muse.ai:8443/"] {
            let u = url(s);
            assert_eq!(classify_navigation(&u), NavZone::Blocked, "{s}");
            assert!(!navigation_allowed_in_webview(&u), "{s}");
            assert!(!eval_allowed(&u), "{s}");
        }
    }

    #[test]
    fn http_di_host_muse_auth_blocked_bukan_external() {
        for s in ["http://muse.ai/", "http://auth.muse.ai/"] {
            assert_eq!(classify_navigation(&url(s)), NavZone::Blocked, "{s}");
        }
    }

    #[test]
    fn skema_berbahaya_blocked() {
        for s in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "blob:https://muse.ai/550e8400-e29b-41d4-a716-446655440000",
            "ftp://example.com/file",
            "about:blank",
            "chrome://settings/",
        ] {
            let u = url(s);
            assert_eq!(classify_navigation(&u), NavZone::Blocked, "{s}");
            assert!(!navigation_allowed_in_webview(&u), "{s}");
            assert!(!eval_allowed(&u), "{s}");
        }
    }

    #[test]
    fn eval_guard_membungkus_dengan_cek_exact_host() {
        let guarded = eval_guard_js("window.__x = 1;");
        assert!(guarded.starts_with("(function(){"));
        assert!(guarded.contains("location.protocol!=='https:'"));
        assert!(guarded.contains("location.hostname!=='muse.ai'"));
        assert!(guarded.ends_with("})();"));
        // Cek guard harus muncul sebelum JS caller.
        let guard_pos = guarded.find("location.hostname").unwrap();
        let js_pos = guarded.find("window.__x").unwrap();
        assert!(guard_pos < js_pos);
        // Expression dan return di dalam JS tetap terbungkus IIFE.
        assert!(eval_guard_js("1 + 1").contains("1 + 1"));
        assert!(eval_guard_js("return 42;").contains("return 42;"));
    }

    // -- UUID + profile path ------------------------------------------------

    #[test]
    fn uuid_canonical_diterima() {
        let id = "550e8400-e29b-41d4-a716-446655440000";
        assert_eq!(parse_account_uuid(id).unwrap().to_string(), id);
        // Huruf besar/mixed diterima, ternormalisasi lowercase.
        assert_eq!(
            parse_account_uuid("550E8400-E29B-41D4-A716-446655440000")
                .unwrap()
                .to_string(),
            id
        );
        assert!(parse_account_uuid("550e8400-E29b-41d4-A716-446655440000").is_some());
    }

    #[test]
    fn uuid_jahat_ditolak() {
        for s in [
            "",
            "../550e8400-e29b-41d4-a716-446655440000",
            "..",
            "/etc/passwd",
            "C:\\Windows\\System32",
            "550e8400e29b41d4a716446655440000", // simple, tanpa hyphen
            "{550e8400-e29b-41d4-a716-446655440000}", // braced
            "urn:uuid:550e8400-e29b-41d4-a716-446655440000",
            "550e8400-e29b-41d4-a716-44665544000",  // kependekan
            "550e8400-e29b-41d4-a716-4466554400000", // kepanjangan
            "550e8400-e29b-41d4-a716-44665544000g", // non-hex
            "550e8400_e29b_41d4_a716_446655440000", // separator salah
            " 550e8400-e29b-41d4-a716-446655440000",
            "550e8400-e29b-41d4-a716-446655440000\n",
            "550e8400/e29b-41d4-a716-446655440000",
            "550e8400-e29b-41d4-a716-44665544000\0",
        ] {
            assert!(parse_account_uuid(s).is_none(), "{s:?}");
        }
    }

    #[test]
    fn profile_dir_valid_dan_belum_ada() {
        let guard = TempGuard::new("profile-ok");
        let profiles = guard.0.join("profiles");
        fs::create_dir_all(&profiles).unwrap();
        let id = "550e8400-e29b-41d4-a716-446655440000";
        let dir = profile_dir_under(&guard.0, id).unwrap();
        assert_eq!(dir, fs::canonicalize(&profiles).unwrap().join(id));
        // Huruf besar ternormalisasi ke folder lowercase yang sama.
        assert_eq!(
            profile_dir_under(&guard.0, &id.to_uppercase()).unwrap(),
            dir
        );
        // Target yang sudah ada sebagai direktori asli juga diterima.
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(profile_dir_under(&guard.0, id).unwrap(), dir);
    }

    #[test]
    fn profile_dir_traversal_dan_id_jahat_ditolak() {
        let guard = TempGuard::new("profile-jahat");
        fs::create_dir_all(guard.0.join("profiles")).unwrap();
        for id in ["../evil", "..", "/etc", "", "bukan-uuid"] {
            assert!(profile_dir_under(&guard.0, id).is_err(), "{id:?}");
        }
    }

    #[test]
    fn profile_dir_profiles_belum_ada_error_dan_tidak_dibuat() {
        let guard = TempGuard::new("profile-missing");
        let id = "550e8400-e29b-41d4-a716-446655440000";
        assert!(profile_dir_under(&guard.0, id).is_err());
        assert!(!guard.0.join("profiles").exists());
    }

    #[cfg(unix)]
    #[test]
    fn profile_dir_symlink_keluar_ditolak() {
        let guard = TempGuard::new("profile-symlink");
        let profiles = guard.0.join("profiles");
        let outside = guard.0.join("outside");
        fs::create_dir_all(&profiles).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let id = "550e8400-e29b-41d4-a716-446655440000";
        std::os::unix::fs::symlink(&outside, profiles.join(id)).unwrap();
        assert!(profile_dir_under(&guard.0, id).is_err());
    }

    #[test]
    fn profile_dir_target_file_ditolak() {
        let guard = TempGuard::new("profile-file");
        let profiles = guard.0.join("profiles");
        fs::create_dir_all(&profiles).unwrap();
        let id = "550e8400-e29b-41d4-a716-446655440000";
        fs::write(profiles.join(id), b"bukan direktori").unwrap();
        assert!(profile_dir_under(&guard.0, id).is_err());
    }

    // -- Updater ------------------------------------------------------------

    fn valid_asset() -> ReleaseAssetMeta {
        ReleaseAssetMeta {
            name: "Muse-Switcher-2.2.0-Linux-x86_64.AppImage".to_string(),
            size: 12_345,
            digest: Some(format!("sha256:{}", "a".repeat(64))),
            browser_download_url: "https://github.com/wisnurafi/muse-switcher/releases/download/v2.2.0/Muse-Switcher-2.2.0-Linux-x86_64.AppImage".to_string(),
        }
    }

    fn validate(asset: &ReleaseAssetMeta) -> Result<ValidatedAsset, AssetReject> {
        validate_release_asset(
            "2.1.1",
            "2.2.0",
            "v2.2.0",
            asset,
            ReleasePlatform::Linux,
            "x86_64",
            "AppImage",
        )
    }

    #[test]
    fn expected_names_arch_dan_ext() {
        assert_eq!(
            expected_linux_asset_names("2.2.0", "x86_64", "deb"),
            vec![
                "Muse-Switcher-2.2.0-Linux-x64.deb",
                "Muse-Switcher-2.2.0-Linux-x86_64.deb",
                "Muse-Switcher-2.2.0-Linux-amd64.deb",
            ]
        );
        assert_eq!(
            expected_linux_asset_names("2.2.0", "aarch64", "AppImage"),
            vec![
                "Muse-Switcher-2.2.0-Linux-aarch64.AppImage",
                "Muse-Switcher-2.2.0-Linux-aarch64.appimage",
                "Muse-Switcher-2.2.0-Linux-arm64.AppImage",
                "Muse-Switcher-2.2.0-Linux-arm64.appimage",
            ]
        );
        // ext appimage lowercase menghasilkan varian yang sama.
        assert_eq!(
            expected_linux_asset_names("2.2.0", "aarch64", "appimage"),
            expected_linux_asset_names("2.2.0", "aarch64", "AppImage")
        );
        assert_eq!(
            expected_linux_asset_names("2.2.0", "riscv64", "tar.gz"),
            vec!["Muse-Switcher-2.2.0-Linux-riscv64.tar.gz"]
        );
    }

    #[test]
    fn semver_ketat_banding_dan_tolak_malformed() {
        assert_eq!(
            compare_semver_strict("2.2.0", "2.1.1"),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_semver_strict("2.10.0", "2.9.9"),
            Some(Ordering::Greater)
        );
        assert_eq!(
            compare_semver_strict("2.2.0", "2.2.0"),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare_semver_strict("1.0.0", "2.0.0"),
            Some(Ordering::Less)
        );
        for bad in [
            "",
            "v2.2.0",
            "2.2",
            "2.2.0.1",
            "2.2.0-beta",
            "2.2.0+build",
            "02.2.0",
            "2..0",
            "2.2.x",
            " 2.2.0",
            "2.2.0 ",
            "99999999999999999999999.0.0",
        ] {
            assert_eq!(compare_semver_strict(bad, "2.2.0"), None, "{bad:?}");
            assert_eq!(compare_semver_strict("2.2.0", bad), None, "{bad:?}");
        }
    }

    #[test]
    fn aset_valid_diterima() {
        let ok = validate(&valid_asset()).unwrap();
        assert_eq!(ok.name, "Muse-Switcher-2.2.0-Linux-x86_64.AppImage");
        assert_eq!(ok.size, 12_345);
        assert_eq!(ok.sha256_hex, "a".repeat(64));
        assert_eq!(ok.arch_token, "x86_64");
        assert_eq!(ok.format, "AppImage");
        assert!(ok.download_url.starts_with("https://github.com/"));
    }

    #[test]
    fn aset_valid_token_alternatif_dan_digest_uppercase() {
        let mut asset = valid_asset();
        asset.name = "Muse-Switcher-2.2.0-Linux-amd64.appimage".to_string();
        asset.browser_download_url = "https://github.com/wisnurafi/muse-switcher/releases/download/v2.2.0/Muse-Switcher-2.2.0-Linux-amd64.appimage".to_string();
        asset.digest = Some(format!("sha256:{}", "AB".repeat(32)));
        let ok = validate(&asset).unwrap();
        assert_eq!(ok.arch_token, "amd64");
        assert_eq!(ok.format, "appimage");
        assert_eq!(ok.sha256_hex, "ab".repeat(32));
    }

    #[test]
    fn downgrade_dan_sama_ditolak() {
        let asset = valid_asset();
        for (current, latest, tag) in [
            ("2.2.0", "2.2.0", "v2.2.0"),
            ("2.3.0", "2.2.0", "v2.2.0"),
            ("2.1.1", "2.2.0-beta", "v2.2.0-beta"),
            ("", "2.2.0", "v2.2.0"),
            ("2.1.1", "", "v"),
        ] {
            assert_eq!(
                validate_release_asset(
                    current,
                    latest,
                    tag,
                    &asset,
                    ReleasePlatform::Linux,
                    "x86_64",
                    "AppImage",
                ),
                Err(AssetReject::DowngradeOrSame),
                "{current} -> {latest}"
            );
        }
    }

    #[test]
    fn tag_tidak_cocok_ditolak() {
        let asset = valid_asset();
        for tag in ["2.2.0", "v2.2.1", "v2.2.0 ", "V2.2.0"] {
            assert_eq!(
                validate_release_asset(
                    "2.1.1",
                    "2.2.0",
                    tag,
                    &asset,
                    ReleasePlatform::Linux,
                    "x86_64",
                    "AppImage",
                ),
                Err(AssetReject::UrlMismatch),
                "{tag:?}"
            );
        }
    }

    #[test]
    fn digest_hilang_dan_malformed_ditolak() {
        let mut asset = valid_asset();
        asset.digest = None;
        assert_eq!(validate(&asset), Err(AssetReject::DigestMissing));

        for bad in [
            String::new(),
            "a".repeat(64),
            format!("sha256:{}", "a".repeat(63)),
            format!("sha256:{}", "a".repeat(65)),
            format!("sha256:{}", "g".repeat(64)),
            format!("SHA256:{}", "a".repeat(64)),
            format!("sha256: {}", "a".repeat(64)),
        ] {
            let mut asset = valid_asset();
            asset.digest = Some(bad.clone());
            assert_eq!(
                validate(&asset),
                Err(AssetReject::DigestMalformed),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn size_tidak_positif_ditolak() {
        for size in [0, -1, i64::MIN] {
            let mut asset = valid_asset();
            asset.size = size;
            assert_eq!(validate(&asset), Err(AssetReject::SizeInvalid));
        }
    }

    #[test]
    fn arch_salah_ditolak_sebagai_arch_mismatch() {
        for token in ["aarch64", "arm64", "riscv64"] {
            let mut asset = valid_asset();
            asset.name = format!("Muse-Switcher-2.2.0-Linux-{token}.AppImage");
            asset.browser_download_url = format!(
                "https://github.com/wisnurafi/muse-switcher/releases/download/v2.2.0/{}",
                asset.name
            );
            assert_eq!(validate(&asset), Err(AssetReject::ArchMismatch), "{token}");
        }
    }

    #[test]
    fn nama_lain_ditolak_sebagai_name_mismatch() {
        for name in [
            "Muse-Switcher-2.3.0-Linux-x86_64.AppImage", // versi beda
            "Muse-Switcher-2.2.0-Linux-x86_64.deb",      // ekstensi beda
            "Muse-Switcher-2.2.0-Windows-x86_64.AppImage",
            "muse-switcher-2.2.0-linux-x86_64.AppImage",
            "evil.AppImage",
            "",
        ] {
            let mut asset = valid_asset();
            asset.name = name.to_string();
            asset.browser_download_url = format!(
                "https://github.com/wisnurafi/muse-switcher/releases/download/v2.2.0/{name}"
            );
            assert_eq!(validate(&asset), Err(AssetReject::NameMismatch), "{name}");
        }
    }

    #[test]
    fn url_salah_ditolak() {
        let name = "Muse-Switcher-2.2.0-Linux-x86_64.AppImage";
        for bad_url in [
            format!("http://github.com/wisnurafi/muse-switcher/releases/download/v2.2.0/{name}"),
            format!("https://evil.com/wisnurafi/muse-switcher/releases/download/v2.2.0/{name}"),
            format!("https://github.com.evil.com/wisnurafi/muse-switcher/releases/download/v2.2.0/{name}"),
            format!("https://user@github.com/wisnurafi/muse-switcher/releases/download/v2.2.0/{name}"),
            format!("https://github.com:8443/wisnurafi/muse-switcher/releases/download/v2.2.0/{name}"),
            format!("https://github.com/wisnurafi/lain/releases/download/v2.2.0/{name}"),
            format!("https://github.com/lain/muse-switcher/releases/download/v2.2.0/{name}"),
            format!("https://github.com/wisnurafi/muse-switcher/releases/download/v9.9.9/{name}"),
            "https://github.com/wisnurafi/muse-switcher/releases/download/v2.2.0/lain.AppImage".to_string(),
            format!("https://github.com/wisnurafi/muse-switcher/releases/download/v2.2.0/{name}?token=x"),
            format!("https://github.com/wisnurafi/muse-switcher/releases/download/v2.2.0/{name}#frag"),
            format!("https://github.com/wisnurafi/muse-switcher/releases/download/v2.2.0/{name}/"),
            "bukan url".to_string(),
        ] {
            let mut asset = valid_asset();
            asset.browser_download_url = bad_url.clone();
            assert_eq!(validate(&asset), Err(AssetReject::UrlMismatch), "{bad_url}");
        }
    }

    fn asset_for_name(name: &str) -> ReleaseAssetMeta {
        ReleaseAssetMeta {
            name: name.to_string(),
            size: 12_345,
            digest: Some(format!("sha256:{}", "b".repeat(64))),
            browser_download_url: format!(
                "https://github.com/wisnurafi/muse-switcher/releases/download/v2.2.0/{name}"
            ),
        }
    }

    fn validate_for(
        asset: &ReleaseAssetMeta,
        platform: ReleasePlatform,
        arch: &str,
        ext: &str,
    ) -> Result<ValidatedAsset, AssetReject> {
        validate_release_asset("2.1.1", "2.2.0", "v2.2.0", asset, platform, arch, ext)
    }

    #[test]
    fn expected_names_windows_macos_persis() {
        assert_eq!(
            expected_release_asset_names(
                "2.2.0",
                ReleasePlatform::Windows,
                "x86_64",
                "exe"
            ),
            vec!["Muse-Switcher-2.2.0-Windows-x64-setup.exe"]
        );
        assert_eq!(
            expected_release_asset_names(
                "2.2.0",
                ReleasePlatform::MacOs,
                "aarch64",
                "dmg"
            ),
            vec!["Muse-Switcher-2.2.0-macOS-universal.dmg"]
        );
        // Aset universal juga untuk Mac Intel (x86_64).
        assert_eq!(
            expected_release_asset_names(
                "2.2.0",
                ReleasePlatform::MacOs,
                "x86_64",
                "dmg"
            ),
            vec!["Muse-Switcher-2.2.0-macOS-universal.dmg"]
        );
        // Arch mesin tanpa aset terbitan: tidak ada kandidat sama sekali.
        assert!(expected_release_asset_names(
            "2.2.0",
            ReleasePlatform::Windows,
            "aarch64",
            "exe"
        )
        .is_empty());
        assert!(expected_release_asset_names(
            "2.2.0",
            ReleasePlatform::MacOs,
            "riscv64",
            "dmg"
        )
        .is_empty());
        // Ekstensi tidak cocok platform: kosong juga (fail-closed).
        assert!(expected_release_asset_names(
            "2.2.0",
            ReleasePlatform::Windows,
            "x86_64",
            "dmg"
        )
        .is_empty());
        assert!(expected_release_asset_names(
            "2.2.0",
            ReleasePlatform::MacOs,
            "aarch64",
            "exe"
        )
        .is_empty());
    }


    #[test]
    fn aset_linux_x64_fixture_workflow_tiap_format_diterima() {
        // Nama persis yang diterbitkan workflow untuk x86_64.
        for (name, ext, format) in [
            ("Muse-Switcher-2.2.0-Linux-x64.AppImage", "AppImage", "AppImage"),
            ("Muse-Switcher-2.2.0-Linux-x64.appimage", "AppImage", "appimage"),
            ("Muse-Switcher-2.2.0-Linux-x64.deb", "deb", "deb"),
            ("Muse-Switcher-2.2.0-Linux-x64.rpm", "rpm", "rpm"),
            (
                "Muse-Switcher-2.2.0-Linux-x64.pkg.tar.zst",
                "pkg.tar.zst",
                "pkg.tar.zst",
            ),
        ] {
            let ok = validate_for(
                &asset_for_name(name),
                ReleasePlatform::Linux,
                "x86_64",
                ext,
            )
            .unwrap();
            assert_eq!(ok.name, name);
            assert_eq!(ok.arch_token, "x64");
            assert_eq!(ok.format, format);
        }
        // Token lama tetap diterima (rilis lama tidak putus).
        for token in ["x86_64", "amd64"] {
            let name = format!("Muse-Switcher-2.2.0-Linux-{token}.deb");
            let ok = validate_for(
                &asset_for_name(&name),
                ReleasePlatform::Linux,
                "x86_64",
                "deb",
            )
            .unwrap();
            assert_eq!(ok.arch_token, token);
        }
    }

    #[test]
    fn aset_linux_x64_nama_menyimpang_ditolak() {
        // Token arch lain / kapitalisasi token: ArchMismatch.
        for name in [
            "Muse-Switcher-2.2.0-Linux-arm64.AppImage",
            "Muse-Switcher-2.2.0-Linux-X64.AppImage",
        ] {
            assert_eq!(
                validate_for(
                    &asset_for_name(name),
                    ReleasePlatform::Linux,
                    "x86_64",
                    "AppImage"
                ),
                Err(AssetReject::ArchMismatch),
                "{name}"
            );
        }
        // Nama x64 persis tapi mesin aarch64: ArchMismatch.
        assert_eq!(
            validate_for(
                &asset_for_name("Muse-Switcher-2.2.0-Linux-x64.AppImage"),
                ReleasePlatform::Linux,
                "aarch64",
                "AppImage"
            ),
            Err(AssetReject::ArchMismatch)
        );
        // Penyimpangan struktur: NameMismatch.
        for (name, ext) in [
            ("Muse-Switcher-2.2.0-Linux-x64.tar.gz", "AppImage"),
            ("Muse-Switcher-2.2.0-Linux-x64-extra.AppImage", "AppImage"),
            ("Muse-Switcher-2.3.0-Linux-x64.AppImage", "AppImage"),
            ("xMuse-Switcher-2.2.0-Linux-x64.AppImage", "AppImage"),
            ("Muse-Switcher-2.2.0-Linux-x64.AppImage.bak", "AppImage"),
            ("Muse-Switcher-2.2.0-linux-x64.AppImage", "AppImage"),
        ] {
            assert_eq!(
                validate_for(
                    &asset_for_name(name),
                    ReleasePlatform::Linux,
                    "x86_64",
                    ext
                ),
                Err(AssetReject::NameMismatch),
                "{name}"
            );
        }
    }

    #[test]
    fn aset_windows_persis_diterima() {
        let asset = asset_for_name("Muse-Switcher-2.2.0-Windows-x64-setup.exe");
        let ok = validate_for(&asset, ReleasePlatform::Windows, "x86_64", "exe")
            .unwrap();
        assert_eq!(ok.name, "Muse-Switcher-2.2.0-Windows-x64-setup.exe");
        assert_eq!(ok.arch_token, "x64");
        assert_eq!(ok.format, "exe");
        assert_eq!(ok.sha256_hex, "b".repeat(64));
    }

    #[test]
    fn aset_macos_persis_diterima() {
        // Universal: diterima di Apple Silicon maupun Mac Intel.
        for arch in ["aarch64", "x86_64"] {
            let asset = asset_for_name("Muse-Switcher-2.2.0-macOS-universal.dmg");
            let ok =
                validate_for(&asset, ReleasePlatform::MacOs, arch, "dmg").unwrap();
            assert_eq!(ok.name, "Muse-Switcher-2.2.0-macOS-universal.dmg");
            assert_eq!(ok.arch_token, "universal");
            assert_eq!(ok.format, "dmg");
        }
    }

    #[test]
    fn aset_windows_nama_menyimpang_ditolak() {
        // Token arch lain pada pola yang sama persis: ArchMismatch.
        for name in [
            "Muse-Switcher-2.2.0-Windows-arm64-setup.exe",
            "Muse-Switcher-2.2.0-Windows-x86_64-setup.exe",
            "Muse-Switcher-2.2.0-Windows-ia32-setup.exe",
        ] {
            assert_eq!(
                validate_for(
                    &asset_for_name(name),
                    ReleasePlatform::Windows,
                    "x86_64",
                    "exe"
                ),
                Err(AssetReject::ArchMismatch),
                "{name}"
            );
        }
        // Nama persis tapi mesin ber-arch lain: tetap ArchMismatch.
        assert_eq!(
            validate_for(
                &asset_for_name("Muse-Switcher-2.2.0-Windows-x64-setup.exe"),
                ReleasePlatform::Windows,
                "aarch64",
                "exe"
            ),
            Err(AssetReject::ArchMismatch)
        );
        // Penyimpangan struktur: NameMismatch.
        for name in [
            "Muse-Switcher-2.2.0-Windows-x64.exe", // tanpa -setup
            "Muse-Switcher-2.2.0-Windows-x64-setup.msi", // suffix salah
            "Muse-Switcher-2.3.0-Windows-x64-setup.exe", // versi beda dari tag
            "xMuse-Switcher-2.2.0-Windows-x64-setup.exe", // prefix tambahan
            "Muse-Switcher-2.2.0-Windows-x64-setup.exe.bak", // suffix tambahan
            "Muse-Switcher-2.2.0-Windows-x64-extra-setup.exe",
            "Muse-Switcher-2.2.0-windows-x64-setup.exe", // kapitalisasi beda
            "Muse-Switcher-2.2.0-Linux-x86_64.deb",      // aset platform lain
            "Muse-Switcher-2.2.0-macOS-universal.dmg",       // aset platform lain
        ] {
            assert_eq!(
                validate_for(
                    &asset_for_name(name),
                    ReleasePlatform::Windows,
                    "x86_64",
                    "exe"
                ),
                Err(AssetReject::NameMismatch),
                "{name}"
            );
        }
    }

    #[test]
    fn aset_macos_nama_menyimpang_ditolak() {
        for name in [
            "Muse-Switcher-2.2.0-macOS-x86_64.dmg",
            "Muse-Switcher-2.2.0-macOS-aarch64.dmg", // token bukan universal persis
            "Muse-Switcher-2.2.0-macOS-arm64.dmg",   // pola lama, bukan universal
            "Muse-Switcher-2.2.0-macOS-x64.dmg",
        ] {
            assert_eq!(
                validate_for(
                    &asset_for_name(name),
                    ReleasePlatform::MacOs,
                    "aarch64",
                    "dmg"
                ),
                Err(AssetReject::ArchMismatch),
                "{name}"
            );
        }
        // Nama persis tapi arch mesin di luar aarch64/x86_64:
        // ArchMismatch, bukan dipilih.
        assert_eq!(
            validate_for(
                &asset_for_name("Muse-Switcher-2.2.0-macOS-universal.dmg"),
                ReleasePlatform::MacOs,
                "riscv64",
                "dmg"
            ),
            Err(AssetReject::ArchMismatch)
        );
        for name in [
            "Muse-Switcher-2.2.0-macOS-universal.pkg", // suffix salah
            "Muse-Switcher-2.2.0-macOS-universal.dmg.bak", // suffix tambahan
            "xMuse-Switcher-2.2.0-macOS-universal.dmg", // prefix tambahan
            "Muse-Switcher-2.3.0-macOS-universal.dmg", // versi beda dari tag
            "Muse-Switcher-2.2.0-MacOS-universal.dmg", // kapitalisasi beda
            "Muse-Switcher-2.2.0-Windows-x64-setup.exe", // aset platform lain
            "Muse-Switcher-2.2.0-Linux-aarch64.AppImage", // aset platform lain
        ] {
            assert_eq!(
                validate_for(
                    &asset_for_name(name),
                    ReleasePlatform::MacOs,
                    "aarch64",
                    "dmg"
                ),
                Err(AssetReject::NameMismatch),
                "{name}"
            );
        }
    }

    #[test]
    fn aset_platform_lain_ditolak_di_linux() {
        for name in [
            "Muse-Switcher-2.2.0-Windows-x64-setup.exe",
            "Muse-Switcher-2.2.0-macOS-universal.dmg",
        ] {
            assert_eq!(
                validate_for(
                    &asset_for_name(name),
                    ReleasePlatform::Linux,
                    "x86_64",
                    "deb"
                ),
                Err(AssetReject::NameMismatch),
                "{name}"
            );
        }
        // Arch salah pada format bertitik tetap ArchMismatch.
        assert_eq!(
            validate_for(
                &asset_for_name("Muse-Switcher-2.2.0-Linux-aarch64.pkg.tar.zst"),
                ReleasePlatform::Linux,
                "x86_64",
                "pkg.tar.zst"
            ),
            Err(AssetReject::ArchMismatch)
        );
    }

    #[test]
    fn digest_hilang_windows_macos_tetap_batal() {
        let mut asset = asset_for_name("Muse-Switcher-2.2.0-Windows-x64-setup.exe");
        asset.digest = None;
        assert_eq!(
            validate_for(&asset, ReleasePlatform::Windows, "x86_64", "exe"),
            Err(AssetReject::DigestMissing)
        );
        let mut asset = asset_for_name("Muse-Switcher-2.2.0-macOS-universal.dmg");
        asset.digest = None;
        assert_eq!(
            validate_for(&asset, ReleasePlatform::MacOs, "aarch64", "dmg"),
            Err(AssetReject::DigestMissing)
        );
        // Digest malformed juga batal di kedua platform.
        let mut asset = asset_for_name("Muse-Switcher-2.2.0-Windows-x64-setup.exe");
        asset.digest = Some("sha256:pendek".to_string());
        assert_eq!(
            validate_for(&asset, ReleasePlatform::Windows, "x86_64", "exe"),
            Err(AssetReject::DigestMalformed)
        );
        let mut asset = asset_for_name("Muse-Switcher-2.2.0-macOS-universal.dmg");
        asset.digest = Some("md5:0123456789abcdef".to_string());
        assert_eq!(
            validate_for(&asset, ReleasePlatform::MacOs, "aarch64", "dmg"),
            Err(AssetReject::DigestMalformed)
        );
    }

    #[test]
    fn url_pin_windows_macos_ditolak_bila_menyimpang() {
        // Repo lain, tag lain, dan nama aset lain pada path: UrlMismatch
        // di Windows maupun macOS, sama seperti Linux.
        let mut asset = asset_for_name("Muse-Switcher-2.2.0-Windows-x64-setup.exe");
        asset.browser_download_url = "https://github.com/lain/muse-switcher/releases/download/v2.2.0/Muse-Switcher-2.2.0-Windows-x64-setup.exe".to_string();
        assert_eq!(
            validate_for(&asset, ReleasePlatform::Windows, "x86_64", "exe"),
            Err(AssetReject::UrlMismatch)
        );
        let mut asset = asset_for_name("Muse-Switcher-2.2.0-macOS-universal.dmg");
        asset.browser_download_url = "https://github.com/wisnurafi/muse-switcher/releases/download/v9.9.9/Muse-Switcher-2.2.0-macOS-universal.dmg".to_string();
        assert_eq!(
            validate_for(&asset, ReleasePlatform::MacOs, "aarch64", "dmg"),
            Err(AssetReject::UrlMismatch)
        );
        let mut asset = asset_for_name("Muse-Switcher-2.2.0-macOS-universal.dmg");
        asset.browser_download_url = "https://github.com/wisnurafi/muse-switcher/releases/download/v2.2.0/Muse-Switcher-2.2.0-Windows-x64-setup.exe".to_string();
        assert_eq!(
            validate_for(&asset, ReleasePlatform::MacOs, "aarch64", "dmg"),
            Err(AssetReject::UrlMismatch)
        );
    }

    #[test]
    fn downgrade_windows_macos_ditolak() {
        let asset = asset_for_name("Muse-Switcher-2.2.0-Windows-x64-setup.exe");
        assert_eq!(
            validate_release_asset(
                "2.2.0",
                "2.2.0",
                "v2.2.0",
                &asset,
                ReleasePlatform::Windows,
                "x86_64",
                "exe"
            ),
            Err(AssetReject::DowngradeOrSame)
        );
        let asset = asset_for_name("Muse-Switcher-2.2.0-macOS-universal.dmg");
        assert_eq!(
            validate_release_asset(
                "2.3.0",
                "2.2.0",
                "v2.2.0",
                &asset,
                ReleasePlatform::MacOs,
                "aarch64",
                "dmg"
            ),
            Err(AssetReject::DowngradeOrSame)
        );
    }

    #[test]
    fn sha256_known_vector_dan_verify() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let actual = sha256_hex(b"abc");
        assert!(verify_sha256_hex(&actual, &actual.to_uppercase()));
        assert!(!verify_sha256_hex(&actual, &sha256_hex(b"abd")));
        assert!(!verify_sha256_hex(&actual, "pendek"));
        assert!(!verify_sha256_hex("zz", "zz"));
        assert!(!verify_sha256_hex("", ""));
    }

    #[test]
    fn asset_reject_display() {
        assert_eq!(AssetReject::DigestMissing.to_string(), "digest aset tidak ada");
        assert!(!format!("{:?}", AssetReject::ArchMismatch).is_empty());
    }

    // -- Blocked navigation -------------------------------------------------

    #[test]
    fn blocked_external_valid_bisa_dibuka() {
        let blocked = make_blocked_navigation(
            &url("https://Example.COM:8443/path?x=1"),
            1_700_000_000_000,
        );
        assert_eq!(blocked.host, "example.com");
        assert_eq!(blocked.scheme, "https");
        assert!(blocked.can_open_external);
        assert_eq!(blocked.at_ms, 1_700_000_000_000);
        assert!(parse_account_uuid(&blocked.id).is_some());
        let opened = validate_open_blocked(&blocked, &blocked.id.clone()).unwrap();
        assert_eq!(opened, "https://example.com:8443/path?x=1");
    }

    #[test]
    fn blocked_id_basi_ditolak() {
        let blocked = make_blocked_navigation(&url("https://example.com/"), 0);
        assert!(validate_open_blocked(&blocked, "id-basi").is_err());
        assert!(validate_open_blocked(&blocked, "").is_err());
        let other = make_blocked_navigation(&url("https://example.com/"), 0);
        assert!(validate_open_blocked(&blocked, &other.id).is_err());
    }

    #[test]
    fn blocked_skema_berbahaya_ditolak() {
        for s in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "data:text/html,halo",
        ] {
            let mut blocked = make_blocked_navigation(&url(s), 0);
            assert!(!blocked.can_open_external, "{s}");
            assert!(validate_open_blocked(&blocked, &blocked.id.clone()).is_err());
            // Walaupun flag ditamper jadi true, cek skema tetap menolak.
            blocked.can_open_external = true;
            assert!(validate_open_blocked(&blocked, &blocked.id.clone()).is_err(), "{s}");
        }
    }

    #[test]
    fn blocked_userinfo_dan_host_berubah_ditolak() {
        let blocked = make_blocked_navigation(&url("https://user@example.com/"), 0);
        assert!(!blocked.can_open_external);
        assert!(validate_open_blocked(&blocked, &blocked.id.clone()).is_err());

        let mut blocked = make_blocked_navigation(&url("https://example.com/"), 0);
        blocked.url = "https://evil.com/".to_string();
        assert!(validate_open_blocked(&blocked, &blocked.id.clone()).is_err());

        let mut blocked = make_blocked_navigation(&url("https://example.com/"), 0);
        blocked.host = "evil.com".to_string();
        assert!(validate_open_blocked(&blocked, &blocked.id.clone()).is_err());
    }

    #[test]
    fn blocked_zona_blocked_tidak_bisa_dibuka_eksternal() {
        // Semua zona Blocked: flag false sejak dibuat, dan validate
        // tetap menolak walau flag dimanipulasi jadi true karena zona
        // divalidasi ulang dari URL tersimpan.
        for s in [
            "http://muse.ai/",           // downgrade host Muse
            "http://auth.muse.ai/",        // downgrade host Auth
            "https://muse.ai:8443/",      // port non-443 zona Muse
            "https://auth.muse.ai:8443/",  // port non-443 zona Auth
            "https://user@example.com/",    // userinfo host lain
            "https://muse.ai@evil.com/",   // userinfo menyamar host Muse
            "https://user:pass@auth.muse.ai/",
            "javascript:alert(1)",          // skema berbahaya
            "file:///etc/passwd",           // skema berbahaya + host kosong
            "data:text/html,halo",
        ] {
            let u = url(s);
            assert_eq!(classify_navigation(&u), NavZone::Blocked, "{s}");
            let mut blocked = make_blocked_navigation(&u, 0);
            assert!(!blocked.can_open_external, "{s}");
            assert!(
                validate_open_blocked(&blocked, &blocked.id.clone()).is_err(),
                "{s}"
            );
            blocked.can_open_external = true;
            assert!(
                validate_open_blocked(&blocked, &blocked.id.clone()).is_err(),
                "flag dimanipulasi tetap harus ditolak: {s}"
            );
        }
    }

    #[test]
    fn blocked_zona_muse_auth_tidak_bisa_dibuka_eksternal() {
        // Hanya zona External yang boleh eksternal; Muse/Auth tempatnya
        // di webview, jadi catatan blocked-nya pun tidak bisa dibuka.
        for s in ["https://muse.ai/", "https://auth.muse.ai/login"] {
            let mut blocked = make_blocked_navigation(&url(s), 0);
            assert!(!blocked.can_open_external, "{s}");
            assert!(
                validate_open_blocked(&blocked, &blocked.id.clone()).is_err(),
                "{s}"
            );
            blocked.can_open_external = true;
            assert!(
                validate_open_blocked(&blocked, &blocked.id.clone()).is_err(),
                "flag dimanipulasi tetap harus ditolak: {s}"
            );
        }
    }

    #[test]
    fn blocked_zona_external_tetap_bisa_dibuka() {
        for s in [
            "https://example.com/path?x=1",
            "http://example.com/path",
            "https://example.com:8443/path",
            "https://evil-muse.ai/",
            "https://muse.ai.evil.com/",
        ] {
            let u = url(s);
            assert_eq!(classify_navigation(&u), NavZone::External, "{s}");
            let blocked = make_blocked_navigation(&u, 0);
            assert!(blocked.can_open_external, "{s}");
            assert_eq!(
                validate_open_blocked(&blocked, &blocked.id.clone()).unwrap(),
                u.to_string(),
                "{s}"
            );
        }
    }

    #[test]
    fn blocked_url_tersimpan_ditukar_ke_zona_blocked_ditolak() {
        // Catatan awalnya External sah, lalu URL tersimpan ditukar ke
        // zona Blocked dengan host yang sama: validasi ulang zona
        // menolak walau flag dan host cocok.
        let mut blocked = make_blocked_navigation(&url("https://example.com/"), 0);
        assert!(blocked.can_open_external);
        // Tukar URL+host+skema tercatat sekalian supaya cek host/skema
        // lolos dan yang menolak murni validasi ulang zona.
        blocked.url = "http://muse.ai/".to_string();
        blocked.host = "muse.ai".to_string();
        blocked.scheme = "http".to_string();
        assert!(blocked.can_open_external);
        assert!(validate_open_blocked(&blocked, &blocked.id.clone()).is_err());
    }

    #[test]
    fn blocked_debug_tidak_membocorkan_url() {
        let blocked = make_blocked_navigation(
            &url("https://example.com/?token=rahasia"),
            0,
        );
        let debug = format!("{blocked:?}");
        assert!(!debug.contains("rahasia"));
        assert!(debug.contains("<redacted>"));
    }

    // -- Izin unix ----------------------------------------------------------

    #[cfg(unix)]
    #[test]
    fn ensure_private_dir_dan_set_private_file_mode() {
        let guard = TempGuard::new("izin");
        let dir = guard.0.join("nested").join("store-dir");
        ensure_private_dir(&dir).unwrap();
        assert_eq!(mode_of(&dir), 0o700);
        // Direktori longgar yang sudah ada dikeraskan juga.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&dir).unwrap();
        assert_eq!(mode_of(&dir), 0o700);

        let file = dir.join("store.json");
        fs::write(&file, b"{}").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        set_private_file(&file).unwrap();
        assert_eq!(mode_of(&file), 0o600);
        assert!(set_private_file(&dir.join("tidak-ada")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn harden_store_permissions_semua_dikeraskan() {
        let guard = TempGuard::new("harden-ok");
        let dir = guard.0.join("store-dir");
        fs::create_dir_all(&dir).unwrap();
        let store = dir.join("store.json");
        let bak = dir.join("store.json.bak");
        fs::write(&store, b"{}").unwrap();
        fs::write(&bak, b"{}").unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&bak, fs::Permissions::from_mode(0o666)).unwrap();

        harden_store_permissions(&dir, &store, &bak).unwrap();
        assert_eq!(mode_of(&dir), 0o700);
        assert_eq!(mode_of(&store), 0o600);
        assert_eq!(mode_of(&bak), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn harden_tetap_mencoba_semua_walau_satu_gagal() {
        let guard = TempGuard::new("harden-gagal");
        let dir = guard.0.join("store-dir");
        fs::create_dir_all(&dir).unwrap();
        let bak = dir.join("store.json.bak");
        fs::write(&bak, b"{}").unwrap();
        fs::set_permissions(&bak, fs::Permissions::from_mode(0o644)).unwrap();

        // Store tidak ada: error dikembalikan, tapi bak tetap dikeraskan.
        let result =
            harden_store_permissions(&dir, &dir.join("tidak-ada.json"), &bak);
        assert!(result.is_err());
        assert_eq!(mode_of(&dir), 0o700);
        assert_eq!(mode_of(&bak), 0o600);
    }

    // -- Temp privat updater ------------------------------------------------

    #[test]
    fn temp_privat_dibuat_dan_finalize() {
        let guard = TempGuard::new("temp-ok");
        let (path, mut file) =
            create_private_temp_file(&guard.0, ".AppImage").unwrap();
        assert_eq!(path.parent().unwrap(), guard.0.join("update-tmp"));
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.ends_with(".AppImage"), "{name}");
        assert!(parse_account_uuid(name.strip_suffix(".AppImage").unwrap()).is_some());
        file.write_all(b"isi aset").unwrap();
        drop(file);

        finalize_private_temp(&path).unwrap();
        let mut isi = String::new();
        File::open(&path).unwrap().read_to_string(&mut isi).unwrap();
        assert_eq!(isi, "isi aset");
    }

    #[test]
    fn temp_privat_ext_disanitasi_dan_nama_unik() {
        let guard = TempGuard::new("temp-sanitasi");
        let (path1, _f1) = create_private_temp_file(&guard.0, "../../evil.sh").unwrap();
        let (path2, _f2) = create_private_temp_file(&guard.0, "AppImage").unwrap();
        assert_ne!(path1, path2);
        assert_eq!(path1.parent().unwrap(), guard.0.join("update-tmp"));
        let name1 = path1.file_name().unwrap().to_string_lossy().into_owned();
        assert!(!name1.contains('/'), "{name1}");
        assert!(name1.ends_with(".evil.sh"), "{name1}");
        let name2 = path2.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name2.ends_with(".AppImage"), "{name2}");
        assert!(path1.exists() && path2.exists());
    }

    #[test]
    fn temp_privat_o_excl_file_ada_gagal() {
        let guard = TempGuard::new("temp-excl");
        let path = guard.0.join("sudah-ada");
        fs::write(&path, b"asli").unwrap();
        let err = create_temp_file_at(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"asli");
    }

    #[cfg(unix)]
    #[test]
    fn temp_privat_mode_file_dan_dir() {
        let guard = TempGuard::new("temp-mode");
        let (path, file) = create_private_temp_file(&guard.0, "AppImage").unwrap();
        assert_eq!(mode_of(&guard.0.join("update-tmp")), 0o700);
        assert_eq!(mode_of(&path), 0o600);
        drop(file);
        finalize_private_temp(&path).unwrap();
        assert_eq!(mode_of(&path), 0o400);
    }

    #[cfg(unix)]
    #[test]
    fn temp_privat_o_excl_symlink_dangling_gagal_dan_finalize_symlink_ditolak() {
        let guard = TempGuard::new("temp-symlink");
        let dangling = guard.0.join("dangling");
        std::os::unix::fs::symlink(guard.0.join("target-tidak-ada"), &dangling)
            .unwrap();
        assert!(create_temp_file_at(&dangling).is_err());
        assert!(finalize_private_temp(&dangling).is_err());

        let real = guard.0.join("real");
        fs::write(&real, b"x").unwrap();
        let link = guard.0.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(finalize_private_temp(&link).is_err());
    }
}
