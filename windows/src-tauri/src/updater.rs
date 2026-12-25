//! Pembaruan aplikasi lewat GitHub Releases, fail-closed.
//!
//! Batch 1: integritas aset diverifikasi dari `digest` SHA-256 yang
//! diterbitkan GitHub Releases API. Digest itu hanya sekuat kepercayaan
//! pada API + TLS; batch berikutnya direncanakan menambah verifikasi
//! tanda tangan minisign atas aset (kunci publik tertanam di aplikasi)
//! supaya kompromi akun/repo GitHub saja tidak cukup untuk menyuplai
//! biner jahat. Desain di sini sengaja tidak menghalangi itu:
//! `VerifiedUpdate` adalah satu-satunya jalur menuju install, jadi
//! verifikasi tanda tangan nanti cukup ditambahkan sebagai syarat
//! tambahan sebelum `VerifiedUpdate` dibuat / sebelum install.
//!
//! Risiko sisa yang diterima di Opsi A (batch 1): file hasil unduhan
//! disimpan privat (0400) di data_dir dan digest diverifikasi dua kali
//! (sesudah unduhan, dan dibaca ulang tepat sebelum install/pkexec),
//! tetapi proses lain dengan uid yang sama masih secara teori bisa
//! menukar isi file di jendela sempit antara verifikasi kedua dan
//! pkexec/rename membacanya. Menutup celah se-uid itu butuh helper
//! privileged / fd-passing, di luar scope batch ini.
//!
//! Tidak ada jalur install tanpa digest terverifikasi: URL unduhan
//! yang belum lolos `validate_release_asset` tidak pernah diekspos ke
//! renderer (`download_url` tetap `None`), dan digest tidak pernah
//! masuk `UpdateState`.
//!
//! Validator berlaku per platform dengan pola nama persis — Linux
//! `Muse-Switcher-<versi>-Linux-<arch>.<ext>`, Windows
//! `Muse-Switcher-<versi>-Windows-x64-setup.exe`, macOS
//! `Muse-Switcher-<versi>-macOS-universal.dmg` — dan picker hanya memilih
//! aset platform+arch mesin ini. Digest fail-closed, pin
//! repo/tag/nama/URL, dan anti-downgrade berlaku di semua platform,
//! dan jalur download/verify yang sama (temp privat + SHA-256 dua
//! kali) wajib lolos sebelum installer Windows dijalankan, paket
//! macOS dibuka, atau pkexec Linux dipanggil. Risiko race se-uid di
//! atas berlaku sama untuk jendela antara verifikasi kedua dan
//! installer/`open`/pkexec membaca file.

use crate::batch1::{
  compare_semver_strict, create_private_temp_file, expected_release_asset_names,
  finalize_private_temp, validate_release_asset, verify_sha256_hex, AssetReject,
  ReleaseAssetMeta, ReleasePlatform, ValidatedAsset,
};
use crate::models::{now_ms, UpdateState};
use futures_util::StreamExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Repo dipin: jangan pernah mengambil release dari repo lain.
const GITHUB_RELEASE_API: &str =
  "https://api.github.com/repos/wisnurafi/muse-switcher/releases/latest";

/// Aset release yang sudah lolos validasi (nama/arsitektur/format/URL/
/// ukuran/digest) beserta versi tujuannya. Digest tinggal di sini,
/// di sisi Rust saja — tidak pernah diserialisasi ke renderer.
#[derive(Clone, Debug)]
pub struct VerifiedUpdate {
  pub asset: ValidatedAsset,
  pub latest_version: String,
}

/// Tag wajib berbentuk `v<versi>`; selain itu ditolak (fail-closed).
fn parse_release_tag(tag: &str) -> Option<String> {
  let version = tag.strip_prefix('v')?;
  if version.is_empty() {
    return None;
  }
  // Versi harus semver ketat menurut batch1 (tanpa tebakan longgar).
  compare_semver_strict(version, version)?;
  Some(version.to_string())
}

/// Alasan penolakan yang aman diekspos ke renderer (tanpa detail aset
/// yang belum tervalidasi).
fn reject_reason(reject: &AssetReject) -> &'static str {
  match reject {
    AssetReject::DigestMissing => "digest_missing",
    AssetReject::DigestMalformed => "digest_malformed",
    AssetReject::SizeInvalid => "size_invalid",
    AssetReject::NameMismatch => "name_mismatch",
    AssetReject::ArchMismatch => "arch_mismatch",
    AssetReject::UrlMismatch => "url_mismatch",
    AssetReject::DowngradeOrSame => "downgrade_or_same",
  }
}

/// Pilih aset yang valid untuk platform+arch ini dari payload release.
/// Murni (tanpa I/O) supaya bisa diuji dengan fixture JSON untuk tiap
/// pola platform, bukan hanya platform host yang menjalankan tes.
///
/// Hanya aset yang lolos `validate_release_asset` untuk `platform`
/// yang boleh keluar dari fungsi ini: aset platform lain, nama
/// menyimpang, dan digest hilang/malformed tidak pernah dipilih.
/// Mengembalikan `(Some(verified), None)` bila ada aset yang lolos
/// validasi penuh, atau `(None, Some(reason))` dengan alasan aman.
/// Downgrade/versi sama selalu ditolak di sini juga, bukan hanya di
/// pemanggil. `arch` adalah `std::env::consts::ARCH` mesin saat ini.
fn select_release_asset(
  val: &Value,
  current_version: &str,
  platform: ReleasePlatform,
  arch: &str,
  ext: &str,
) -> (Option<VerifiedUpdate>, Option<String>) {
  let tag = val.get("tag_name").and_then(|v| v.as_str()).unwrap_or("");
  let Some(latest_version) = parse_release_tag(tag) else {
    return (None, Some("asset_unavailable".to_string()));
  };
  match compare_semver_strict(&latest_version, current_version) {
    Some(Ordering::Greater) => {}
    Some(_) => return (None, Some("downgrade_or_same".to_string())),
    None => return (None, Some("asset_unavailable".to_string())),
  }

  let Some(assets) = val.get("assets").and_then(|a| a.as_array()) else {
    return (None, Some("asset_unavailable".to_string()));
  };

  // Alasan dari kandidat pertama yang tampaknya untuk platform ini
  // adalah yang paling informatif (mis. digest hilang pada paket
  // untuk distro ini); aset platform/format lain yang ditolak tidak
  // relevan dan tidak boleh menutupi alasan sebenarnya. Kandidat
  // platform ini dikenali dari ekstensi cocok atau awalan nama pola
  // platform+versi ini (menangkap suffix salah/ekstra).
  // Awalan pola hanya untuk Windows/macOS (satu format resmi);
  // di Linux aset format distro lain tetap tidak relevan.
  let platform_prefix = match platform {
    ReleasePlatform::Linux => None,
    ReleasePlatform::Windows => {
      Some(format!("Muse-Switcher-{latest_version}-Windows-"))
    }
    ReleasePlatform::MacOs => {
      Some(format!("Muse-Switcher-{latest_version}-macOS-"))
    }
  };
  // Bila lebih dari satu aset lolos (mis. Linux `x64` workflow dan
  // token lama `x86_64`/`amd64`), pilih menurut urutan
  // `expected_release_asset_names` — token resmi workflow (`x64`)
  // menang atas token lama, apa pun urutan aset di payload API.
  let expected_names =
    expected_release_asset_names(&latest_version, platform, arch, ext);
  let mut best: Option<(usize, VerifiedUpdate)> = None;
  let mut first_matching_reason: Option<String> = None;
  for a in assets {
    let meta = ReleaseAssetMeta {
      name: a
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string(),
      size: a.get("size").and_then(|v| v.as_i64()).unwrap_or(-1),
      digest: a
        .get("digest")
        .and_then(|v| v.as_str())
        .map(String::from),
      browser_download_url: a
        .get("browser_download_url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string(),
    };
    match validate_release_asset(
      current_version,
      &latest_version,
      tag,
      &meta,
      platform,
      arch,
      ext,
    ) {
      Ok(asset) => {
        let rank = expected_names
          .iter()
          .position(|name| name == &asset.name)
          .unwrap_or(usize::MAX);
        let better = best
          .as_ref()
          .map_or(true, |(best_rank, _)| rank < *best_rank);
        if better {
          best = Some((
            rank,
            VerifiedUpdate {
              asset,
              latest_version: latest_version.clone(),
            },
          ));
        }
      }
      Err(reject) => {
        if first_matching_reason.is_none()
          && (meta
            .name
            .to_lowercase()
            .ends_with(&format!(".{}", ext.to_lowercase()))
            || platform_prefix
              .as_ref()
              .map_or(false, |prefix| meta.name.starts_with(prefix)))
        {
          first_matching_reason = Some(reject_reason(&reject).to_string());
        }
      }
    }
  }
  match best {
    Some((_, verified)) => (Some(verified), None),
    None => (
      None,
      Some(first_matching_reason.unwrap_or_else(|| "asset_unavailable".to_string())),
    ),
  }
}

/// Platform + ekstensi aset untuk mesin ini, ekstensi tanpa titik
/// sesuai konvensi `validate_release_asset`. `None` = platform tanpa
/// jalur auto-update (fail-closed: tidak ada aset yang ditawarkan).
fn current_platform_asset() -> Option<(ReleasePlatform, &'static str)> {
  if cfg!(windows) {
    Some((ReleasePlatform::Windows, "exe"))
  } else if cfg!(target_os = "linux") {
    Some((
      ReleasePlatform::Linux,
      match linux_asset_ext() {
        ".pkg.tar.zst" => "pkg.tar.zst",
        ".deb" => "deb",
        ".rpm" => "rpm",
        _ => "AppImage",
      },
    ))
  } else if cfg!(target_os = "macos") {
    Some((ReleasePlatform::MacOs, "dmg"))
  } else {
    None
  }
}

fn check_failed(
  mut st: UpdateState,
  message: String,
  http_status: Option<u16>,
) -> (UpdateState, Option<VerifiedUpdate>) {
  st.status = "error".into();
  st.has_update = false;
  st.asset_available = false;
  st.download_url = None;
  st.message_code = Some("update.checkFailed".into());
  st.message_params = match http_status {
    Some(code) => json!({ "httpStatus": code }),
    None => json!({}),
  };
  st.message = Some(message);
  (st, None)
}

/// Cek release terbaru. Mengembalikan state untuk renderer plus, bila
/// ada pembaruan dengan aset tervalidasi, `VerifiedUpdate` yang wajib
/// disimpan pemanggil di sisi Rust untuk `download_and_install_verified`.
/// Pembaruan tanpa aset valid tetap dilaporkan (`has_update = true`,
/// `asset_available = false`, `download_url = None`) — fail-closed.
pub async fn fetch_latest_github_release(
  current_version: &str,
) -> (UpdateState, Option<VerifiedUpdate>) {
  let mut st = UpdateState::initial(current_version);
  st.checked_at_ms = Some(now_ms());
  let client = match reqwest::Client::builder()
    .timeout(Duration::from_secs(15))
    .user_agent(if cfg!(windows) {
      "Muse-Switcher-Windows"
    } else if cfg!(target_os = "linux") {
      "Muse-Switcher-Linux"
    } else {
      "Muse-Switcher"
    })
    .build()
  {
    Ok(c) => c,
    Err(e) => {
      return check_failed(st, format!("Gagal memeriksa pembaruan: {e}"), None);
    }
  };

  let resp = match client
    .get(GITHUB_RELEASE_API)
    .header("Accept", "application/vnd.github+json")
    .send()
    .await
  {
    Ok(r) => r,
    Err(e) => {
      return check_failed(
        st,
        format!("Tidak dapat terhubung ke GitHub Releases: {e}"),
        None,
      );
    }
  };
  if !resp.status().is_success() {
    let code = resp.status().as_u16();
    return check_failed(
      st,
      format!("Pemeriksaan pembaruan gagal (HTTP {code})"),
      Some(code),
    );
  }
  let Ok(val) = resp.json::<Value>().await else {
    return check_failed(st, "Gagal membaca informasi versi".into(), None);
  };

  let tag = val.get("tag_name").and_then(|v| v.as_str()).unwrap_or("");
  let Some(latest) = parse_release_tag(tag) else {
    return check_failed(st, "Format versi rilis tidak dikenali".into(), None);
  };

  st.latest_version = Some(latest.clone());
  st.release_title = val.get("name").and_then(|v| v.as_str()).map(String::from);
  st.release_notes = val.get("body").and_then(|v| v.as_str()).map(String::from);
  st.release_url = val.get("html_url").and_then(|v| v.as_str()).map(String::from);
  st.published_at = val.get("published_at").and_then(|v| v.as_str()).map(String::from);

  match compare_semver_strict(&latest, current_version) {
    Some(Ordering::Greater) => {}
    Some(_) => {
      // Downgrade atau versi sama: bukan pembaruan, jangan tawarkan aset.
      st.status = "up_to_date".into();
      st.has_update = false;
      st.asset_available = false;
      st.asset_reason = None;
      st.download_url = None;
      st.asset_name = None;
      st.asset_size = None;
      st.message_code = Some("update.upToDate".into());
      st.message_params = json!({ "version": current_version });
      st.message = Some(format!(
        "Sudah versi terbaru (v{current_version})"
      ));
      return (st, None);
    }
    None => {
      return check_failed(st, "Format versi rilis tidak dikenali".into(), None);
    }
  }

  st.has_update = true;
  st.status = "available".into();

  let selected = current_platform_asset().map(|(platform, ext)| {
    select_release_asset(
      &val,
      current_version,
      platform,
      std::env::consts::ARCH,
      ext,
    )
  });

  match selected {
    Some((Some(verified), _)) => {
      st.asset_available = true;
      st.asset_format = Some(verified.asset.format.clone());
      st.asset_arch = Some(verified.asset.arch_token.clone());
      st.asset_reason = None;
      st.download_url = Some(verified.asset.download_url.clone());
      st.asset_name = Some(verified.asset.name.clone());
      st.asset_size = Some(verified.asset.size as i64);
      st.message_code = Some("update.available".into());
      st.message_params = json!({ "version": latest });
      st.message = Some(format!("Versi baru v{latest} tersedia"));
      (st, Some(verified))
    }
    other => {
      // Ada pembaruan, tapi tidak ada aset yang lolos validasi untuk
      // platform/arsitektur ini. Fail-closed: tanpa URL unduhan.
      let reason = other
        .and_then(|(_, reason)| reason)
        .unwrap_or_else(|| "asset_unavailable".to_string());
      st.asset_available = false;
      st.asset_format = None;
      st.asset_arch = None;
      st.asset_reason = Some(reason.clone());
      st.download_url = None;
      st.asset_name = None;
      st.asset_size = None;
      st.message_code = Some("update.assetUnavailable".into());
      st.message_params = json!({ "version": latest, "reason": reason });
      st.message = Some(format!(
        "Versi baru v{latest} tersedia, tetapi paket untuk sistem ini belum dapat diverifikasi"
      ));
      (st, None)
    }
  }
}

enum DownloadError {
  /// Error jaringan: boleh dicoba lagi (maks. 3 percobaan total).
  Retryable(String),
  /// Size/digest tidak cocok atau error lokal: batal, tanpa fallback.
  Fatal(String),
}

/// SHA-256 sebuah file, dibaca streaming supaya paket besar tidak
/// perlu dimuat utuh ke memori.
fn hash_file(path: &Path) -> std::io::Result<String> {
  use std::io::Read;
  let mut file = std::fs::File::open(path)?;
  let mut hasher = Sha256::new();
  let mut buf = [0u8; 64 * 1024];
  loop {
    let n = file.read(&mut buf)?;
    if n == 0 {
      break;
    }
    hasher.update(&buf[..n]);
  }
  Ok(format!("{:x}", hasher.finalize()))
}

/// Satu percobaan unduhan: streaming ke file privat di `data_dir`
/// (bukan temp publik), SHA-256 dihitung sambil streaming, ukuran
/// wajib persis, digest diverifikasi (pertama), lalu file difinalisasi
/// (fsync + chmod 0400).
async fn download_once(
  client: &reqwest::Client,
  data_dir: &Path,
  verified: &VerifiedUpdate,
  on_progress: &mut (dyn FnMut(f64, String, String) + Send),
) -> Result<PathBuf, DownloadError> {
  let asset = &verified.asset;
  let (path, mut file) = create_private_temp_file(data_dir, &asset.format)
    .map_err(|e| DownloadError::Fatal(format!("update.installFailed: gagal membuat file sementara: {e}")))?;

  let cleanup_path = path.clone();
  let result = async move {
    // Redirect default reqwest dibiarkan: GitHub mengalihkan ke CDN,
    // dan URL awalnya sudah tervalidasi menunjuk repo+tag+aset ini.
    let resp = client
      .get(&asset.download_url)
      .send()
      .await
      .map_err(|e| DownloadError::Retryable(format!("update.downloadFailed: gagal mengunduh paket pembaruan: {e}")))?;
    if !resp.status().is_success() {
      let code = resp.status().as_u16();
      let msg = format!("update.downloadFailed: unduhan gagal (HTTP {code})");
      return Err(if code >= 500 {
        DownloadError::Retryable(msg)
      } else {
        DownloadError::Fatal(msg)
      });
    }

    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
      let bytes = chunk.map_err(|e| {
        DownloadError::Retryable(format!("update.downloadFailed: unduhan terputus: {e}"))
      })?;
      file.write_all(&bytes).map_err(|e| {
        DownloadError::Fatal(format!("update.installFailed: gagal menulis file sementara: {e}"))
      })?;
      hasher.update(&bytes);
      downloaded += bytes.len() as u64;
      if downloaded > asset.size {
        // Lebih besar dari ukuran tervalidasi: pasti bukan aset ini.
        return Err(DownloadError::Fatal(format!(
          "update.sizeMismatch: ukuran paket tidak cocok ({downloaded} > {} byte)",
          asset.size
        )));
      }
      let prog = (downloaded as f64 / asset.size as f64).clamp(0.05, 0.95);
      let mb = downloaded as f64 / (1024.0 * 1024.0);
      on_progress(
        prog,
        "update.downloading".into(),
        format!("Mengunduh pembaruan ({mb:.1} MB)…"),
      );
    }
    file.flush().map_err(|e| {
      DownloadError::Fatal(format!("update.installFailed: gagal menulis file sementara: {e}"))
    })?;
    drop(file);

    if downloaded != asset.size {
      return Err(DownloadError::Fatal(format!(
        "update.sizeMismatch: ukuran paket tidak cocok ({downloaded}/{} byte)",
        asset.size
      )));
    }

    on_progress(
      0.96,
      "update.verifying".into(),
      "Memverifikasi paket pembaruan…".into(),
    );
    let actual = format!("{:x}", hasher.finalize());
    if !verify_sha256_hex(&actual, &asset.sha256_hex) {
      return Err(DownloadError::Fatal(
        "update.digestMismatch: verifikasi SHA-256 paket pembaruan gagal".into(),
      ));
    }

    finalize_private_temp(&path).map_err(|e| {
      DownloadError::Fatal(format!("update.installFailed: gagal mengamankan file sementara: {e}"))
    })?;
    Ok(path.clone())
  }
  .await;

  if result.is_err() {
    let _ = std::fs::remove_file(&cleanup_path);
  }
  result
}

/// Unduh aset tervalidasi, verifikasi digest dua kali, lalu install.
///
/// Callback menerima `(progress, message_code, message_id)`; message_id
/// adalah teks Bahasa Indonesia sebagai fallback renderer.
///
/// Error dikembalikan sebagai `"<kode>: <pesan>"` dengan kode salah
/// satu dari `update.digestMismatch`, `update.sizeMismatch`,
/// `update.downloadFailed`, `update.downgradeOrSame`,
/// `update.installFailed`.
pub async fn download_and_install_verified(
  data_dir: &Path,
  verified: &VerifiedUpdate,
  current_version: &str,
  mut on_progress: impl FnMut(f64, String, String) + Send,
) -> Result<PathBuf, String> {
  // Re-validasi anti-downgrade tepat sebelum unduhan: versi terpasang
  // bisa saja sudah berubah sejak pengecekan terakhir.
  match compare_semver_strict(&verified.latest_version, current_version) {
    Some(Ordering::Greater) => {}
    _ => {
      return Err(format!(
        "update.downgradeOrSame: versi tujuan v{} tidak lebih baru dari v{current_version}",
        verified.latest_version
      ));
    }
  }
  if verified.asset.size == 0 {
    return Err("update.sizeMismatch: ukuran paket pembaruan tidak valid".into());
  }
  // Validasi ulang penuh tepat sebelum unduhan, untuk semua platform:
  // nama pola persis platform+arch mesin ini, pin repo/tag/URL, ukuran,
  // dan bentuk digest wajib lolos lagi. `VerifiedUpdate` yang tidak
  // berasal dari picker (atau sudah diubah) tidak pernah sampai ke
  // unduhan apalagi installer/`open`/pkexec.
  let Some((platform, _ext)) = current_platform_asset() else {
    return Err(
      "update.installFailed: sistem ini tidak mendukung pembaruan otomatis, unduh manual dari GitHub"
        .into(),
    );
  };
  let revalidated = validate_release_asset(
    current_version,
    &verified.latest_version,
    &format!("v{}", verified.latest_version),
    &ReleaseAssetMeta {
      name: verified.asset.name.clone(),
      size: i64::try_from(verified.asset.size).unwrap_or(-1),
      digest: Some(format!("sha256:{}", verified.asset.sha256_hex)),
      browser_download_url: verified.asset.download_url.clone(),
    },
    platform,
    std::env::consts::ARCH,
    &verified.asset.format,
  )
  .map_err(|reject| {
    format!(
      "update.installFailed: paket pembaruan tidak lolos validasi ulang ({reject})"
    )
  })?;
  if revalidated != verified.asset {
    return Err(
      "update.installFailed: paket pembaruan tidak lolos validasi ulang".into(),
    );
  }

  let client = reqwest::Client::builder()
    .timeout(Duration::from_secs(300))
    .http1_only()
    .user_agent(if cfg!(windows) {
      "Muse-Switcher-Windows"
    } else if cfg!(target_os = "linux") {
      "Muse-Switcher-Linux"
    } else {
      "Muse-Switcher"
    })
    .build()
    .map_err(|e| format!("update.downloadFailed: gagal menyiapkan unduhan: {e}"))?;

  // Retry maks. 3 hanya untuk error jaringan. Digest/size mismatch
  // langsung batal tanpa fallback — mengulang unduhan yang isinya
  // salah tidak akan membuatnya benar.
  let mut last_err = String::from("update.downloadFailed: gagal mengunduh paket pembaruan");
  let mut downloaded_path: Option<PathBuf> = None;
  for attempt in 1..=3 {
    if attempt > 1 {
      on_progress(
        0.05,
        "update.downloading".into(),
        format!("Koneksi terganggu, mencoba lagi ({attempt}/3)…"),
      );
      tokio::time::sleep(Duration::from_millis(900)).await;
    }
    match download_once(&client, data_dir, verified, &mut on_progress).await {
      Ok(path) => {
        downloaded_path = Some(path);
        break;
      }
      Err(DownloadError::Retryable(e)) => last_err = e,
      Err(DownloadError::Fatal(e)) => return Err(e),
    }
  }
  let path = match downloaded_path {
    Some(p) => p,
    None => return Err(last_err),
  };

  // Verifikasi kedua: baca ulang file dari disk tepat sebelum
  // install/pkexec, jangan percaya hash dari aliran unduhan saja.
  on_progress(
    0.97,
    "update.verifying".into(),
    "Memverifikasi paket pembaruan…".into(),
  );
  let second = hash_file(&path)
    .map_err(|e| format!("update.installFailed: gagal membaca paket pembaruan: {e}"))?;
  if !verify_sha256_hex(&second, &verified.asset.sha256_hex) {
    let _ = std::fs::remove_file(&path);
    return Err(
      "update.digestMismatch: verifikasi SHA-256 paket pembaruan gagal".into(),
    );
  }

  // File paket tetap 0400: pkexec membacanya sebagai root, jadi tidak
  // perlu (dan tidak boleh) dibuat bisa ditulis sebelum install.
  if let Err(e) = install_verified(&path, verified, &mut on_progress) {
    let _ = std::fs::remove_file(&path);
    return Err(e);
  }
  Ok(path)
}

/// Which release asset matches how this copy was installed. Spawning a
/// downloaded AppImage next to a package install never updates the
/// installed binary (and the single-instance guard makes the new copy
/// exit immediately), so Linux must fetch its own package format.
fn linux_asset_ext() -> &'static str {
  if std::env::var_os("APPIMAGE").is_some() {
    ".appimage"
  } else if PathBuf::from("/etc/arch-release").exists() {
    ".pkg.tar.zst"
  } else if PathBuf::from("/etc/debian_version").exists() {
    ".deb"
  } else if PathBuf::from("/etc/fedora-release").exists()
    || PathBuf::from("/etc/redhat-release").exists()
  {
    ".rpm"
  } else {
    ".appimage"
  }
}

/// Relaunch `exe` only after this process has exited. Launching the new
/// copy while the old one still runs trips the single-instance guard:
/// the new process just focuses the old window and dies, then the old
/// process exits for the "restart" and nothing is left running.
#[cfg(unix)]
#[allow(dead_code)]
fn relaunch_after_exit(exe: &Path) -> Result<(), String> {
  let pid = std::process::id();
  Command::new("sh")
    .arg("-c")
    .arg("while kill -0 \"$1\" 2>/dev/null; do sleep 0.2; done; exec \"$2\"")
    .arg("sh")
    .arg(pid.to_string())
    .arg(exe)
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .spawn()
    .map_err(|e| format!("update.installFailed: gagal menjadwalkan mulai ulang: {e}"))?;
  Ok(())
}

/// Install file yang digest-nya sudah terverifikasi dua kali. Ini
/// satu-satunya fungsi install; tidak ada jalur lain menuju installer.
/// Windows menjalankan installer .exe, macOS membuka .dmg, Linux
/// pkexec/AppImage — semuanya hanya dari file terverifikasi ini, dan
/// format yang tidak sesuai platform ditolak sebelum apa pun dibuka.
fn install_verified(
  path: &Path,
  verified: &VerifiedUpdate,
  on_progress: &mut (dyn FnMut(f64, String, String) + Send),
) -> Result<(), String> {
  let format = verified.asset.format.to_lowercase();

  #[cfg(windows)]
  {
    // Fail-closed: hanya installer .exe tervalidasi yang dijalankan.
    // File di sini sudah lolos download privat + SHA-256 dua kali di
    // `download_and_install_verified`; tidak ada jalur lain ke sini.
    if format != "exe" {
      return Err(
        "update.installFailed: format paket tidak sesuai platform, unduh manual dari GitHub"
          .into(),
      );
    }
    on_progress(
      0.98,
      "update.installing".into(),
      "Memulai installer pembaruan…".into(),
    );
    Command::new(path)
      .spawn()
      .map_err(|e| format!("update.installFailed: gagal memulai installer: {e}"))?;
    on_progress(
      1.0,
      "update.installing".into(),
      "Installer pembaruan dimulai".into(),
    );
    return Ok(());
  }

  #[cfg(target_os = "macos")]
  {
    // Fail-closed: hanya .dmg tervalidasi yang dibuka, sesudah jalur
    // download privat + SHA-256 dua kali yang sama seperti Linux.
    if format != "dmg" {
      return Err(
        "update.installFailed: format paket tidak sesuai platform, unduh manual dari GitHub"
          .into(),
      );
    }
    on_progress(
      0.98,
      "update.installing".into(),
      "Membuka paket pembaruan…".into(),
    );
    Command::new("open")
      .arg(path)
      .spawn()
      .map_err(|e| format!("update.installFailed: gagal membuka paket pembaruan: {e}"))?;
    on_progress(
      1.0,
      "update.installing".into(),
      "Paket pembaruan dibuka".into(),
    );
    return Ok(());
  }

  #[cfg(target_os = "linux")]
  {
    use std::os::unix::fs::PermissionsExt;

    if format == "appimage" {
      // AppImage harus executable, sedangkan file terverifikasi
      // sengaja 0400. Salin ke file staged, verifikasi digest salinan
      // itu, baru chmod 0755 staged sesudah verifikasi — file sumber
      // terverifikasi tidak pernah dibuat bisa dieksekusi/ditulis.
      let target = std::env::var_os("APPIMAGE").map(PathBuf::from);
      let staged = match &target {
        // Di samping target supaya rename atomik satu filesystem.
        Some(t) => t.with_extension("AppImage.update"),
        None => path.with_extension("staged.AppImage"),
      };
      std::fs::copy(path, &staged).map_err(|e| {
        format!("update.installFailed: gagal menulis file pembaruan: {e}")
      })?;
      let staged_hash = hash_file(&staged).map_err(|e| {
        let _ = std::fs::remove_file(&staged);
        format!("update.installFailed: gagal membaca file pembaruan: {e}")
      })?;
      if !verify_sha256_hex(&staged_hash, &verified.asset.sha256_hex) {
        let _ = std::fs::remove_file(&staged);
        return Err(
          "update.digestMismatch: verifikasi SHA-256 paket pembaruan gagal".into(),
        );
      }
      std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| {
          format!("update.installFailed: gagal menyiapkan file pembaruan: {e}")
        })?;

      on_progress(
        0.98,
        "update.installing".into(),
        "Memasang pembaruan…".into(),
      );
      let launch = match &target {
        Some(t) => {
          std::fs::rename(&staged, t).map_err(|e| {
            format!("update.installFailed: gagal mengganti versi saat ini: {e}")
          })?;
          t.clone()
        }
        None => staged,
      };
      on_progress(
        1.0,
        "update.relaunching".into(),
        "Memulai ulang aplikasi…".into(),
      );
      return relaunch_after_exit(&launch);
    }

    // Paket sistem: install sungguhan (satu prompt kata sandi GUI via
    // pkexec), tunggu selesai, baru jadwalkan relaunch. Install gagal
    // adalah error yang dilihat pengguna, bukan keluar diam-diam.
    // File paket tetap 0400; pkexec/pacman/apt-get/dnf membacanya
    // sebagai root.
    let (prog, args): (&str, Vec<&str>) = match format.as_str() {
      "pkg.tar.zst" => ("pacman", vec!["-U", "--noconfirm"]),
      "deb" => ("apt-get", vec!["install", "-y"]),
      "rpm" => ("dnf", vec!["install", "-y"]),
      _ => {
        return Err(
          "update.installFailed: format paket tidak didukung, unduh manual dari GitHub"
            .into(),
        )
      }
    };
    on_progress(
      0.98,
      "update.pkexecPrompt".into(),
      "Masukkan kata sandi untuk memasang pembaruan…".into(),
    );
    let mut child = Command::new("pkexec")
      .arg(prog)
      .args(&args)
      .arg(path)
      .spawn()
      .map_err(|e| {
        format!("update.installFailed: gagal memulai pemasangan sistem (pkexec): {e}")
      })?;
    on_progress(
      0.99,
      "update.installing".into(),
      "Memasang pembaruan…".into(),
    );
    let status = child.wait().map_err(|e| {
      format!("update.installFailed: gagal menunggu pemasangan sistem: {e}")
    })?;
    if !status.success() {
      return Err(format!(
        "update.installFailed: pemasangan sistem gagal ({prog} kode keluar {:?}), versi saat ini tidak berubah",
        status.code()
      ));
    }
    let exe = std::env::current_exe()
      .map_err(|e| format!("update.installFailed: gagal menemukan program saat ini: {e}"))?;
    on_progress(
      1.0,
      "update.relaunching".into(),
      "Memulai ulang aplikasi…".into(),
    );
    return relaunch_after_exit(&exe);
  }

  #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
  {
    let _ = (path, &format, on_progress);
    Err("update.installFailed: sistem ini tidak mendukung pembaruan otomatis, unduh manual dari GitHub".into())
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  const DIGEST: &str =
    "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

  fn release_fixture(assets: Value) -> Value {
    json!({
      "tag_name": "v2.2.0",
      "name": "Muse Switcher v2.2.0",
      "assets": assets,
    })
  }

  fn asset_fixture(name: &str, digest: Option<&str>) -> Value {
    json!({
      "name": name,
      "size": 12_345_678,
      "digest": digest,
      "browser_download_url": format!(
        "https://github.com/wisnurafi/muse-switcher/releases/download/v2.2.0/{name}"
      ),
    })
  }

  #[test]
  fn parse_tag_wajib_prefix_v() {
    assert_eq!(parse_release_tag("v2.2.0").as_deref(), Some("2.2.0"));
    assert_eq!(parse_release_tag("2.2.0"), None);
    assert_eq!(parse_release_tag("v"), None);
    assert_eq!(parse_release_tag(""), None);
    assert_eq!(parse_release_tag("vbukan-versi"), None);
  }

  #[test]
  fn aset_valid_terpilih() {
    let val = release_fixture(json!([asset_fixture(
      "Muse-Switcher-2.2.0-Linux-x86_64.deb",
      Some(DIGEST),
    )]));
    let (verified, reason) =
      select_release_asset(&val, "2.1.1", ReleasePlatform::Linux, "x86_64", "deb");
    assert_eq!(reason, None);
    let verified = verified.expect("aset valid harus terpilih");
    assert_eq!(verified.latest_version, "2.2.0");
    assert_eq!(verified.asset.size, 12_345_678);
  }

  #[test]
  fn digest_hilang_ditolak() {
    let val = release_fixture(json!([asset_fixture(
      "Muse-Switcher-2.2.0-Linux-x86_64.deb",
      None,
    )]));
    let (verified, reason) =
      select_release_asset(&val, "2.1.1", ReleasePlatform::Linux, "x86_64", "deb");
    assert!(verified.is_none());
    assert_eq!(reason.as_deref(), Some("digest_missing"));
  }

  #[test]
  fn arsitektur_salah_ditolak() {
    let val = release_fixture(json!([asset_fixture(
      "Muse-Switcher-2.2.0-Linux-aarch64.deb",
      Some(DIGEST),
    )]));
    let (verified, reason) =
      select_release_asset(&val, "2.1.1", ReleasePlatform::Linux, "x86_64", "deb");
    assert!(verified.is_none());
    assert!(
      matches!(reason.as_deref(), Some("arch_mismatch") | Some("name_mismatch")),
      "alasan tak terduga: {reason:?}"
    );
  }

  #[test]
  fn downgrade_dan_versi_sama_ditolak() {
    let val = release_fixture(json!([asset_fixture(
      "Muse-Switcher-2.2.0-Linux-x86_64.deb",
      Some(DIGEST),
    )]));
    for current in ["2.2.0", "2.3.0"] {
      let (verified, reason) =
        select_release_asset(&val, current, ReleasePlatform::Linux, "x86_64", "deb");
      assert!(verified.is_none());
      assert_eq!(reason.as_deref(), Some("downgrade_or_same"));
    }
  }

  #[test]
  fn tanpa_aset_cocok_asset_unavailable() {
    let val = release_fixture(json!([asset_fixture(
      "Muse-Switcher-2.2.0-Windows-x64-setup.exe",
      Some(DIGEST),
    )]));
    let (verified, reason) =
      select_release_asset(&val, "2.1.1", ReleasePlatform::Linux, "x86_64", "deb");
    assert!(verified.is_none());
    assert_eq!(reason.as_deref(), Some("asset_unavailable"));

    let val = release_fixture(json!([]));
    let (verified, reason) =
      select_release_asset(&val, "2.1.1", ReleasePlatform::Linux, "x86_64", "deb");
    assert!(verified.is_none());
    assert_eq!(reason.as_deref(), Some("asset_unavailable"));
  }

  /// Release campur tiga platform seperti rilis sungguhan.
  fn release_campur() -> Value {
    release_fixture(json!([
      asset_fixture("Muse-Switcher-2.2.0-Linux-x64.deb", Some(DIGEST)),
      asset_fixture("Muse-Switcher-2.2.0-Windows-x64-setup.exe", Some(DIGEST)),
      asset_fixture("Muse-Switcher-2.2.0-macOS-universal.dmg", Some(DIGEST)),
    ]))
  }

  #[test]
  fn picker_windows_memilih_aset_windows_persis() {
    let val = release_campur();
    let (verified, reason) = select_release_asset(
      &val,
      "2.1.1",
      ReleasePlatform::Windows,
      "x86_64",
      "exe",
    );
    assert_eq!(reason, None);
    let verified = verified.expect("aset Windows persis harus terpilih");
    assert_eq!(verified.asset.name, "Muse-Switcher-2.2.0-Windows-x64-setup.exe");
    assert_eq!(verified.asset.arch_token, "x64");
    assert_eq!(verified.asset.format, "exe");
    assert_eq!(verified.latest_version, "2.2.0");
  }

  #[test]
  fn picker_macos_memilih_aset_macos_persis() {
    // Universal: terpilih di Apple Silicon maupun Mac Intel.
    for arch in ["aarch64", "x86_64"] {
      let val = release_campur();
      let (verified, reason) =
        select_release_asset(&val, "2.1.1", ReleasePlatform::MacOs, arch, "dmg");
      assert_eq!(reason, None);
      let verified = verified.expect("aset macOS persis harus terpilih");
      assert_eq!(verified.asset.name, "Muse-Switcher-2.2.0-macOS-universal.dmg");
      assert_eq!(verified.asset.arch_token, "universal");
      assert_eq!(verified.asset.format, "dmg");
    }
  }

  #[test]
  fn picker_linux_memilih_aset_linux_di_release_campur() {
    let val = release_campur();
    let (verified, reason) =
      select_release_asset(&val, "2.1.1", ReleasePlatform::Linux, "x86_64", "deb");
    assert_eq!(reason, None);
    let verified = verified.expect("aset Linux harus terpilih");
    assert_eq!(verified.asset.name, "Muse-Switcher-2.2.0-Linux-x64.deb");
    assert_eq!(verified.asset.arch_token, "x64");
  }

  #[test]
  fn picker_tidak_memilih_aset_platform_lain() {
    // Hanya aset platform lain yang tersedia: tidak ada yang dipilih,
    // untuk picker platform mana pun.
    let hanya_windows_macos = release_fixture(json!([
      asset_fixture("Muse-Switcher-2.2.0-Windows-x64-setup.exe", Some(DIGEST)),
      asset_fixture("Muse-Switcher-2.2.0-macOS-universal.dmg", Some(DIGEST)),
    ]));
    let (verified, reason) = select_release_asset(
      &hanya_windows_macos,
      "2.1.1",
      ReleasePlatform::Linux,
      "x86_64",
      "deb",
    );
    assert!(verified.is_none());
    assert_eq!(reason.as_deref(), Some("asset_unavailable"));

    let hanya_linux_macos = release_fixture(json!([
      asset_fixture("Muse-Switcher-2.2.0-Linux-x86_64.deb", Some(DIGEST)),
      asset_fixture("Muse-Switcher-2.2.0-macOS-universal.dmg", Some(DIGEST)),
    ]));
    let (verified, reason) = select_release_asset(
      &hanya_linux_macos,
      "2.1.1",
      ReleasePlatform::Windows,
      "x86_64",
      "exe",
    );
    assert!(verified.is_none());
    assert_eq!(reason.as_deref(), Some("asset_unavailable"));

    let hanya_linux_windows = release_fixture(json!([
      asset_fixture("Muse-Switcher-2.2.0-Linux-aarch64.AppImage", Some(DIGEST)),
      asset_fixture("Muse-Switcher-2.2.0-Windows-x64-setup.exe", Some(DIGEST)),
    ]));
    let (verified, reason) = select_release_asset(
      &hanya_linux_windows,
      "2.1.1",
      ReleasePlatform::MacOs,
      "aarch64",
      "dmg",
    );
    assert!(verified.is_none());
    assert_eq!(reason.as_deref(), Some("asset_unavailable"));
  }

  #[test]
  fn picker_arch_mesin_tanpa_aset_ditolak() {
    // Windows ARM64 tidak punya aset terbitan dan arch macOS di luar
    // aarch64/x86_64 tidak dilayani aset universal: nama persis
    // platform itu pun tidak dipilih.
    let val = release_campur();
    let (verified, reason) = select_release_asset(
      &val,
      "2.1.1",
      ReleasePlatform::Windows,
      "aarch64",
      "exe",
    );
    assert!(verified.is_none());
    assert_eq!(reason.as_deref(), Some("arch_mismatch"));

    let (verified, reason) =
      select_release_asset(&val, "2.1.1", ReleasePlatform::MacOs, "riscv64", "dmg");
    assert!(verified.is_none());
    assert_eq!(reason.as_deref(), Some("arch_mismatch"));
  }

  #[test]
  fn picker_linux_x64_workflow_menang_atas_token_lama() {
    // Token lama muncul duluan di payload; x64 workflow tetap menang.
    let val = release_fixture(json!([
      asset_fixture("Muse-Switcher-2.2.0-Linux-amd64.deb", Some(DIGEST)),
      asset_fixture("Muse-Switcher-2.2.0-Linux-x86_64.deb", Some(DIGEST)),
      asset_fixture("Muse-Switcher-2.2.0-Linux-x64.deb", Some(DIGEST)),
    ]));
    let (verified, reason) =
      select_release_asset(&val, "2.1.1", ReleasePlatform::Linux, "x86_64", "deb");
    assert_eq!(reason, None);
    let verified = verified.expect("aset Linux x64 harus terpilih");
    assert_eq!(verified.asset.name, "Muse-Switcher-2.2.0-Linux-x64.deb");
    assert_eq!(verified.asset.arch_token, "x64");
  }

  #[test]
  fn picker_nama_menyimpang_windows_ditolak() {
    for name in [
      "Muse-Switcher-2.2.0-Windows-arm64-setup.exe", // arch salah
      "Muse-Switcher-2.2.0-Windows-x64.exe",         // suffix salah
      "Muse-Switcher-2.2.0-Windows-x64-setup.msi",   // suffix salah
      "Muse-Switcher-2.3.0-Windows-x64-setup.exe",   // versi beda dari tag
      "xMuse-Switcher-2.2.0-Windows-x64-setup.exe",  // prefix tambahan
      "Muse-Switcher-2.2.0-Windows-x64-setup.exe.bak", // suffix tambahan
    ] {
      let val = release_fixture(json!([asset_fixture(name, Some(DIGEST))]));
      let (verified, reason) = select_release_asset(
        &val,
        "2.1.1",
        ReleasePlatform::Windows,
        "x86_64",
        "exe",
      );
      assert!(verified.is_none(), "{name}");
      assert!(reason.is_some(), "{name}");
    }
  }

  #[test]
  fn picker_nama_menyimpang_macos_ditolak() {
    for name in [
      "Muse-Switcher-2.2.0-macOS-x86_64.dmg",  // arch salah
      "Muse-Switcher-2.2.0-macOS-aarch64.dmg", // token bukan universal persis
      "Muse-Switcher-2.2.0-macOS-arm64.dmg",   // pola lama, bukan universal
      "Muse-Switcher-2.2.0-macOS-universal.pkg",   // suffix salah
      "Muse-Switcher-2.3.0-macOS-universal.dmg",   // versi beda dari tag
      "xMuse-Switcher-2.2.0-macOS-universal.dmg",  // prefix tambahan
      "Muse-Switcher-2.2.0-macOS-universal.dmg.bak", // suffix tambahan
    ] {
      let val = release_fixture(json!([asset_fixture(name, Some(DIGEST))]));
      let (verified, reason) = select_release_asset(
        &val,
        "2.1.1",
        ReleasePlatform::MacOs,
        "aarch64",
        "dmg",
      );
      assert!(verified.is_none(), "{name}");
      assert!(reason.is_some(), "{name}");
    }
  }

  #[test]
  fn picker_nama_menyimpang_linux_ditolak() {
    for name in [
      "Muse-Switcher-2.2.0-Linux-aarch64.deb", // arch salah
      "Muse-Switcher-2.3.0-Linux-x86_64.deb",  // versi beda dari tag
      "xMuse-Switcher-2.2.0-Linux-x86_64.deb", // prefix tambahan
      "Muse-Switcher-2.2.0-Linux-x86_64.deb.bak", // suffix tambahan
    ] {
      let val = release_fixture(json!([asset_fixture(name, Some(DIGEST))]));
      let (verified, reason) = select_release_asset(
        &val,
        "2.1.1",
        ReleasePlatform::Linux,
        "x86_64",
        "deb",
      );
      assert!(verified.is_none(), "{name}");
      assert!(reason.is_some(), "{name}");
    }
  }

  #[test]
  fn digest_hilang_windows_macos_tetap_batal() {
    let val = release_fixture(json!([asset_fixture(
      "Muse-Switcher-2.2.0-Windows-x64-setup.exe",
      None,
    )]));
    let (verified, reason) = select_release_asset(
      &val,
      "2.1.1",
      ReleasePlatform::Windows,
      "x86_64",
      "exe",
    );
    assert!(verified.is_none());
    assert_eq!(reason.as_deref(), Some("digest_missing"));

    let val = release_fixture(json!([asset_fixture(
      "Muse-Switcher-2.2.0-macOS-universal.dmg",
      None,
    )]));
    let (verified, reason) =
      select_release_asset(&val, "2.1.1", ReleasePlatform::MacOs, "aarch64", "dmg");
    assert!(verified.is_none());
    assert_eq!(reason.as_deref(), Some("digest_missing"));

    // Digest malformed juga batal, bukan fallback ke aset tanpa digest.
    let val = release_fixture(json!([asset_fixture(
      "Muse-Switcher-2.2.0-Windows-x64-setup.exe",
      Some("sha256:pendek"),
    )]));
    let (verified, reason) = select_release_asset(
      &val,
      "2.1.1",
      ReleasePlatform::Windows,
      "x86_64",
      "exe",
    );
    assert!(verified.is_none());
    assert_eq!(reason.as_deref(), Some("digest_malformed"));
  }

  #[test]
  fn downgrade_windows_macos_ditolak_di_picker() {
    let val = release_campur();
    for current in ["2.2.0", "2.3.0"] {
      let (verified, reason) = select_release_asset(
        &val,
        current,
        ReleasePlatform::Windows,
        "x86_64",
        "exe",
      );
      assert!(verified.is_none(), "{current}");
      assert_eq!(reason.as_deref(), Some("downgrade_or_same"));

      let (verified, reason) = select_release_asset(
        &val,
        current,
        ReleasePlatform::MacOs,
        "aarch64",
        "dmg",
      );
      assert!(verified.is_none(), "{current}");
      assert_eq!(reason.as_deref(), Some("downgrade_or_same"));
    }
  }

  #[test]
  fn url_menyimpang_windows_macos_ditolak_di_picker() {
    // Nama persis tapi URL menunjuk repo lain: pin URL menolak.
    let mut asset = asset_fixture("Muse-Switcher-2.2.0-Windows-x64-setup.exe", Some(DIGEST));
    asset["browser_download_url"] = json!(
      "https://github.com/lain/muse-switcher/releases/download/v2.2.0/Muse-Switcher-2.2.0-Windows-x64-setup.exe"
    );
    let val = release_fixture(json!([asset]));
    let (verified, reason) = select_release_asset(
      &val,
      "2.1.1",
      ReleasePlatform::Windows,
      "x86_64",
      "exe",
    );
    assert!(verified.is_none());
    assert_eq!(reason.as_deref(), Some("url_mismatch"));

    let mut asset = asset_fixture("Muse-Switcher-2.2.0-macOS-universal.dmg", Some(DIGEST));
    asset["browser_download_url"] = json!(
      "https://github.com/wisnurafi/muse-switcher/releases/download/v9.9.9/Muse-Switcher-2.2.0-macOS-universal.dmg"
    );
    let val = release_fixture(json!([asset]));
    let (verified, reason) =
      select_release_asset(&val, "2.1.1", ReleasePlatform::MacOs, "aarch64", "dmg");
    assert!(verified.is_none());
    assert_eq!(reason.as_deref(), Some("url_mismatch"));
  }
}
