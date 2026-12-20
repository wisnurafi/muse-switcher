use crate::models::{now_ms, UpdateState};
use futures_util::StreamExt;
use serde_json::Value;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

const GITHUB_RELEASE_API: &str =
  "https://api.github.com/repos/wisnurafi/muse-switcher/releases/latest";

fn compare_semver(a: &str, b: &str) -> std::cmp::Ordering {
  let parse = |s: &str| -> Vec<u32> {
    s.trim()
      .trim_start_matches('v')
      .split('.')
      .map(|p| p.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(0))
      .collect()
  };
  let va = parse(a);
  let vb = parse(b);
  let len = va.len().max(vb.len());
  for i in 0..len {
    let x = *va.get(i).unwrap_or(&0);
    let y = *vb.get(i).unwrap_or(&0);
    if x != y {
      return x.cmp(&y);
    }
  }
  std::cmp::Ordering::Equal
}

pub async fn fetch_latest_github_release(current_version: &str) -> UpdateState {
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
      st.status = "error".into();
      st.message = Some(format!("检查更新失败：{e}"));
      return st;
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
      st.status = "error".into();
      st.message = Some(format!("无法连接 GitHub Releases：{e}"));
      return st;
    }
  };
  if !resp.status().is_success() {
    st.status = "error".into();
    st.message = Some(format!("检查更新返回 HTTP {}", resp.status().as_u16()));
    return st;
  }
  let Ok(val) = resp.json::<Value>().await else {
    st.status = "error".into();
    st.message = Some("解析版本信息失败".into());
    return st;
  };
  let tag = val.get("tag_name").and_then(|v| v.as_str()).unwrap_or("");
  let latest = tag.trim_start_matches('v').to_string();
  let has_update = !latest.is_empty()
    && compare_semver(&latest, current_version) == std::cmp::Ordering::Greater;

  let mut dl_url: Option<String> = None;
  let mut asset_name: Option<String> = None;
  let mut asset_size: Option<i64> = None;
  if let Some(assets) = val.get("assets").and_then(|a| a.as_array()) {
    let wanted_ext = if cfg!(windows) {
      ".exe"
    } else if cfg!(target_os = "linux") {
      linux_asset_ext()
    } else {
      ".dmg"
    };
    let pick = assets.iter().find(|a| {
      let n = a
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_lowercase();
      n.ends_with(wanted_ext)
        && (!cfg!(windows) || n.contains("windows") || n.contains("setup"))
        && (!cfg!(target_os = "linux") || n.contains("linux"))
    });
    if let Some(a) = pick {
      dl_url = a.get("browser_download_url").and_then(|v| v.as_str()).map(String::from);
      asset_name = a.get("name").and_then(|v| v.as_str()).map(String::from);
      asset_size = a.get("size").and_then(|v| v.as_i64());
    }
  }

  st.latest_version = if latest.is_empty() { None } else { Some(latest.clone()) };
  st.has_update = has_update;
  st.release_title = val.get("name").and_then(|v| v.as_str()).map(String::from);
  st.release_notes = val.get("body").and_then(|v| v.as_str()).map(String::from);
  st.release_url = val.get("html_url").and_then(|v| v.as_str()).map(String::from);
  st.download_url = dl_url;
  st.asset_name = asset_name;
  st.asset_size = asset_size;
  st.published_at = val.get("published_at").and_then(|v| v.as_str()).map(String::from);
  st.status = if has_update {
    "available".into()
  } else {
    "up_to_date".into()
  };
  st.message = Some(if has_update {
    format!("发现新版本 v{latest}")
  } else {
    format!("当前已是最新版本 v{current_version}")
  });
  st
}

pub async fn download_and_launch_windows_installer<F>(
  download_url: &str,
  expected_size: Option<i64>,
  mut on_progress: F,
) -> Result<PathBuf, String>
where
  F: FnMut(f64, String),
{
  let ext = if cfg!(windows) {
    "exe"
  } else if cfg!(target_os = "linux") {
    match linux_asset_ext() {
      ".pkg.tar.zst" => "pkg.tar.zst",
      ".deb" => "deb",
      ".rpm" => "rpm",
      _ => "AppImage",
    }
  } else {
    "dmg"
  };
  let out_path = std::env::temp_dir().join(format!("Muse-Switcher-Update-{}.{ext}", now_ms()));
  let mut last_err = String::from("下载更新包失败");
  let mut downloaded_ok = false;

  for attempt in 1..=3 {
    if attempt > 1 {
      on_progress(0.05, format!("网络波动，正在第 {attempt} 次重试下载…"));
      tokio::time::sleep(Duration::from_millis(900)).await;
    }
    let _ = std::fs::remove_file(&out_path);
    let client = match reqwest::Client::builder()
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
    {
      Ok(c) => c,
      Err(e) => {
        last_err = e.to_string();
        continue;
      }
    };
    let resp = match client.get(download_url).send().await {
      Ok(r) => r,
      Err(e) => {
        last_err = format!("下载更新包失败：{e}");
        continue;
      }
    };
    if !resp.status().is_success() {
      last_err = format!("下载返回 HTTP {}", resp.status().as_u16());
      continue;
    }
    let total = resp
      .content_length()
      .map(|v| v as i64)
      .or(expected_size)
      .unwrap_or(0);
    let mut file = match File::create(&out_path) {
      Ok(f) => f,
      Err(e) => return Err(format!("创建临时安装文件失败：{e}")),
    };
    let mut downloaded: i64 = 0;
    let mut stream = resp.bytes_stream();
    let mut stream_err: Option<String> = None;
    while let Some(chunk) = stream.next().await {
      match chunk {
        Ok(bytes) => {
          if let Err(e) = file.write_all(&bytes) {
            stream_err = Some(e.to_string());
            break;
          }
          downloaded += bytes.len() as i64;
          let prog = if total > 0 {
            (downloaded as f64 / total as f64).clamp(0.05, 0.98)
          } else {
            0.5
          };
          let mb = (downloaded as f64) / (1024.0 * 1024.0);
          on_progress(prog, format!("正在下载更新包（{mb:.1} MB）…"));
        }
        Err(e) => {
          stream_err = Some(format!("下载中断：{e}"));
          break;
        }
      }
    }
    let _ = file.flush();
    if let Some(e) = stream_err {
      last_err = e;
      continue;
    }
    // A truncated download must never reach the installer: when the
    // release asset size is known, require an exact match.
    if downloaded >= 100_000 && (total <= 0 || downloaded == total) {
      downloaded_ok = true;
      break;
    }
    last_err = format!("下载文件不完整（{downloaded}/{total} 字节）");
  }

  if !downloaded_ok {
    let _ = std::fs::remove_file(&out_path);
    return Err(last_err);
  }
  on_progress(1.0, "正在启动安装程序…".into());
  install_downloaded(&out_path)?;
  Ok(out_path)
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
fn relaunch_after_exit(exe: &PathBuf) -> Result<(), String> {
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
    .map_err(|e| format!("无法安排重启：{e}"))?;
  Ok(())
}

fn install_downloaded(out_path: &PathBuf) -> Result<(), String> {
  #[cfg(windows)]
  {
    Command::new(out_path)
      .spawn()
      .map_err(|e| format!("无法启动安装程序：{e}"))?;
    Ok(())
  }
  #[cfg(target_os = "macos")]
  {
    Command::new("open")
      .arg(out_path)
      .spawn()
      .map_err(|e| format!("无法打开安装包：{e}"))?;
    Ok(())
  }
  #[cfg(target_os = "linux")]
  {
    use std::os::unix::fs::PermissionsExt;
    let name = out_path
      .file_name()
      .map(|n| n.to_string_lossy().to_lowercase())
      .unwrap_or_default();
    if name.ends_with(".appimage") {
      let _ = std::fs::set_permissions(out_path, std::fs::Permissions::from_mode(0o755));
      // Running as an AppImage: replace that file, then relaunch it
      // once this process is gone.
      if let Some(appimage) = std::env::var_os("APPIMAGE") {
        let target = PathBuf::from(&appimage);
        let staged = target.with_extension("AppImage.update");
        std::fs::copy(out_path, &staged).map_err(|e| format!("无法写入更新文件：{e}"))?;
        let _ = std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755));
        std::fs::rename(&staged, &target).map_err(|e| format!("无法替换当前版本：{e}"))?;
        return relaunch_after_exit(&target);
      }
      return relaunch_after_exit(out_path);
    }
    // System package: install for real (one GUI password prompt via
    // pkexec), wait for it, and only then arrange the relaunch. A
    // failed install is an error the user sees, not a silent exit.
    let (prog, args): (&str, Vec<&str>) = if name.ends_with(".pkg.tar.zst") {
      ("pacman", vec!["-U", "--noconfirm"])
    } else if name.ends_with(".deb") {
      ("apt-get", vec!["install", "-y"])
    } else if name.ends_with(".rpm") {
      ("dnf", vec!["install", "-y"])
    } else {
      return Err("不支持的安装包格式，请前往 GitHub 手动下载".into());
    };
    let status = Command::new("pkexec")
      .arg(prog)
      .args(&args)
      .arg(out_path)
      .status()
      .map_err(|e| format!("无法启动系统安装（pkexec）：{e}"))?;
    if !status.success() {
      return Err(format!(
        "系统安装失败（{prog} 退出码 {:?}），当前版本未更改",
        status.code()
      ));
    }
    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序：{e}"))?;
    relaunch_after_exit(&exe)
  }
  #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
  {
    let _ = out_path;
    Err("此系统不支持自动更新，请前往 GitHub 手动下载".into())
  }
}
