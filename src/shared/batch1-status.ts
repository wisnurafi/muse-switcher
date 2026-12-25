// Batch 1 (task 9) pure status logic: store health, update asset
// availability, update message codes, blocked navigation.
// Kept dependency-free so it can be probed without the app shell.

export type StoreHealthStatus =
  | "ok"
  | "recovered_from_backup"
  | "recovery_read_only"
  | "save_error";

export interface StoreHealth {
  status: StoreHealthStatus;
  message: string | null;
  canPersist: boolean;
}

export interface BlockedNavigation {
  id: string;
  host: string;
  scheme: string;
  canOpenExternal: boolean;
  atMs: number;
}

export type UpdateAssetReason = "asset_missing" | "asset_arch_mismatch" | "digest_missing";

export interface UpdateAssetFields {
  hasUpdate: boolean;
  downloadUrl: string | null;
  assetAvailable?: boolean;
  assetFormat?: string | null;
  assetArch?: string | null;
  assetReason?: string | null;
  messageCode?: string | null;
  messageParams?: Record<string, string | number> | null;
  message?: string | null;
  latestVersion?: string | null;
}

const STORE_HEALTH_STATUSES: StoreHealthStatus[] = [
  "ok",
  "recovered_from_backup",
  "recovery_read_only",
  "save_error",
];

/**
 * Normalise the snapshot storeHealth field. A missing/invalid field
 * (older backend) is treated as ok/canPersist true so the UI never
 * locks itself without a backend decision. canPersist defaults from
 * the status when the backend omits it: read-only recovery cannot
 * persist, everything else can.
 */
export function normalizeStoreHealth(raw: unknown): StoreHealth {
  if (!raw || typeof raw !== "object") {
    return { status: "ok", message: null, canPersist: true };
  }
  const obj = raw as Record<string, unknown>;
  const status = STORE_HEALTH_STATUSES.includes(obj.status as StoreHealthStatus)
    ? (obj.status as StoreHealthStatus)
    : "ok";
  const message = typeof obj.message === "string" && obj.message.trim() ? obj.message : null;
  const canPersist =
    typeof obj.canPersist === "boolean" ? obj.canPersist : status !== "recovery_read_only";
  return { status, message, canPersist };
}

export type StoreHealthBannerKind = "none" | "warning" | "error";

export function storeHealthBannerKind(health: StoreHealth): StoreHealthBannerKind {
  if (health.status === "recovered_from_backup") return "warning";
  if (health.status === "recovery_read_only" || health.status === "save_error") return "error";
  return "none";
}

/** Red banners stay until the backend status clears; yellow may dismiss. */
export function storeHealthBannerDismissible(health: StoreHealth): boolean {
  return health.status === "recovered_from_backup";
}

/** Data-mutating actions are disabled only when persistence is off. */
export function storeHealthAllowsMutation(health: StoreHealth): boolean {
  return health.canPersist && health.status !== "recovery_read_only";
}

/**
 * A success toast must not claim a save happened while save_error is
 * active. Callers pass the toast they were about to show.
 */
export function storeHealthSuppressesSuccess(health: StoreHealth): boolean {
  return health.status === "save_error";
}

export interface UpdateAssetView {
  /** True when an update exists but no installable asset for this system. */
  unavailable: boolean;
  reason: string | null;
  format: string | null;
  arch: string | null;
}

/**
 * Decide the "update available, no asset" state. New backends send
 * assetAvailable explicitly; older backends are inferred from
 * hasUpdate && !downloadUrl so the dead-end is fixed either way.
 */
export function updateAssetView(upd: UpdateAssetFields | null | undefined): UpdateAssetView {
  if (!upd || !upd.hasUpdate) {
    return { unavailable: false, reason: null, format: null, arch: null };
  }
  const unavailable =
    typeof upd.assetAvailable === "boolean" ? !upd.assetAvailable : !upd.downloadUrl;
  if (!unavailable) {
    return { unavailable: false, reason: null, format: null, arch: null };
  }
  return {
    unavailable: true,
    reason: upd.assetReason ?? null,
    format: upd.assetFormat ?? null,
    arch: upd.assetArch ?? null,
  };
}

export type Batch1Lang = "id-ID" | "en-US" | "zh-CN";

type Tri = { en: string; id: string; zh: string };

function pick(lang: Batch1Lang, text: Tri): string {
  if (lang === "id-ID") return text.id;
  if (lang === "zh-CN") return text.zh;
  return text.en;
}

function fill(template: string, params: Record<string, string | number>): string {
  return template.replace(/\{(\w+)\}/g, (whole, key: string) =>
    key in params ? String(params[key]) : whole
  );
}

const UPDATE_MESSAGES: Record<string, Tri> = {
  "update.checking": {
    en: "Checking GitHub for the latest version…",
    id: "Memeriksa versi terbaru di GitHub…",
    zh: "正在检查 GitHub 最新版本…",
  },
  "update.available": {
    en: "New version v{version} available",
    id: "Versi baru v{version} tersedia",
    zh: "发现新版本 v{version}",
  },
  "update.upToDate": {
    en: "Already on the latest version v{version}",
    id: "Sudah versi terbaru v{version}",
    zh: "当前已是最新版本 v{version}",
  },
  "update.checkFailed": {
    en: "Update check failed",
    id: "Pemeriksaan update gagal",
    zh: "检查更新失败",
  },
  "update.noAsset": {
    en: "No package for this system in the release yet. Download it manually from GitHub.",
    id: "Paket untuk sistem ini belum ada di rilis. Unduh manual dari GitHub.",
    zh: "此系统的安装包尚未提供，请前往 GitHub 手动下载。",
  },
  "update.downloading": {
    en: "Downloading the update package…",
    id: "Mengunduh paket update…",
    zh: "正在下载更新包…",
  },
  "update.downloadRetry": {
    en: "Network hiccup, retrying the download (attempt {attempt})…",
    id: "Jaringan goyah, mencoba unduh lagi (percobaan {attempt})…",
    zh: "网络波动，正在第 {attempt} 次重试下载…",
  },
  "update.downloadFailed": {
    en: "Update download failed",
    id: "Unduhan update gagal",
    zh: "下载更新包失败",
  },
  "update.downloadIncomplete": {
    en: "Download incomplete ({downloaded}/{total} bytes)",
    id: "Unduhan tidak lengkap ({downloaded}/{total} byte)",
    zh: "下载文件不完整（{downloaded}/{total} 字节）",
  },
  "update.installing": {
    en: "Starting the installer…",
    id: "Memulai pemasangan…",
    zh: "正在启动安装程序…",
  },
  "update.pkexecPrompt": {
    en: "Enter your system password to install the update",
    id: "Masukkan kata sandi sistem untuk memasang update",
    zh: "请输入系统密码以安装更新",
  },
  "update.installFailed": {
    en: "System install failed; the current version was not changed",
    id: "Pemasangan sistem gagal, versi saat ini tidak berubah",
    zh: "系统安装失败，当前版本未更改",
  },
  "update.unsupportedFormat": {
    en: "Unsupported package format. Download it manually from GitHub.",
    id: "Format paket tidak didukung. Unduh manual dari GitHub.",
    zh: "不支持的安装包格式，请前往 GitHub 手动下载。",
  },
  "update.verifying": {
    en: "Verifying the downloaded update…",
    id: "Memverifikasi update yang diunduh…",
    zh: "正在验证已下载的更新…",
  },
  "update.digestMismatch": {
    en: "The downloaded update did not match its checksum and was not installed",
    id: "Update yang diunduh tidak cocok dengan checksum-nya dan tidak dipasang",
    zh: "下载的更新与校验和不匹配，未安装",
  },
  "update.assetUnavailable": {
    en: "No installable package for this system in the release yet. Download it manually from GitHub.",
    id: "Paket yang bisa dipasang untuk sistem ini belum ada di rilis. Unduh manual dari GitHub.",
    zh: "此系统的安装包尚未提供，请前往 GitHub 手动下载。",
  },
  "update.relaunching": {
    en: "Restarting to finish the update…",
    id: "Memulai ulang untuk menyelesaikan update…",
    zh: "正在重启以完成更新…",
  },
  "update.relaunchFailed": {
    en: "Could not schedule the restart",
    id: "Tidak bisa menjadwalkan mulai ulang",
    zh: "无法安排重启",
  },
};

/**
 * Render an update message from its stable code. Returns null for an
 * unknown/missing code so the caller can fall back to the legacy
 * free-form message through the old translation path.
 */
export function updateMessageText(
  upd: UpdateAssetFields | null | undefined,
  lang: Batch1Lang
): string | null {
  const code = upd?.messageCode;
  if (!code) return null;
  const entry = UPDATE_MESSAGES[code];
  if (!entry) return null;
  const params: Record<string, string | number> = { ...(upd?.messageParams ?? {}) };
  if (params.version === undefined && upd?.latestVersion) params.version = upd.latestVersion;
  return fill(pick(lang, entry), params);
}

/** Localised reason line for the no-asset state. */
export function updateAssetReasonText(view: UpdateAssetView, lang: Batch1Lang): string {
  if (view.reason === "asset_arch_mismatch") {
    return fill(
      pick(lang, {
        en: "This update has no package for the {arch} architecture yet. Download it manually from GitHub.",
        id: "Update ini belum punya paket untuk arsitektur {arch}. Unduh manual dari GitHub.",
        zh: "此更新尚未提供 {arch} 架构的安装包，请前往 GitHub 手动下载。",
      }),
      { arch: view.arch ?? "?" }
    );
  }
  if (view.reason === "digest_missing") {
    return pick(lang, {
      en: "This update cannot be verified because its checksum is missing, so automatic install is off. Download it manually from GitHub.",
      id: "Update ini tidak bisa diverifikasi karena checksum-nya tidak ada, jadi pemasangan otomatis dimatikan. Unduh manual dari GitHub.",
      zh: "此更新缺少校验和，无法验证，自动安装已关闭，请前往 GitHub 手动下载。",
    });
  }
  if (view.format) {
    return fill(
      pick(lang, {
        en: "This update has no {format} package for this distro in the release yet. Download it manually from GitHub.",
        id: "Update ini belum punya paket {format} untuk distro ini di rilis. Unduh manual dari GitHub.",
        zh: "此更新尚未提供适用于此发行版的 {format} 安装包，请前往 GitHub 手动下载。",
      }),
      { format: view.format }
    );
  }
  return pick(lang, {
    en: "This update has no installable package for this system in the release yet. Download it manually from GitHub.",
    id: "Update ini belum punya paket yang bisa dipasang untuk sistem ini di rilis. Unduh manual dari GitHub.",
    zh: "此更新尚未提供适用于此系统的安装包，请前往 GitHub 手动下载。",
  });
}

/**
 * Normalise lastBlockedNavigation. Only http/https ever render an
 * open-in-browser action; anything else is dropped so a stray scheme
 * can never become a button. The full URL never reaches the renderer.
 */
export function normalizeBlockedNavigation(raw: unknown): BlockedNavigation | null {
  if (!raw || typeof raw !== "object") return null;
  const obj = raw as Record<string, unknown>;
  const id = typeof obj.id === "string" ? obj.id.trim() : "";
  const host = typeof obj.host === "string" ? obj.host.trim() : "";
  const scheme = typeof obj.scheme === "string" ? obj.scheme.trim().toLowerCase() : "";
  if (!id || !host || (scheme !== "http" && scheme !== "https")) return null;
  const canOpenExternal = obj.canOpenExternal === true;
  const atMs = typeof obj.atMs === "number" && Number.isFinite(obj.atMs) ? obj.atMs : 0;
  return { id, host, scheme, canOpenExternal, atMs };
}
