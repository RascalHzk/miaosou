import { invoke } from '@tauri-apps/api/tauri';

/**
 * 托盘开关（Tauri v1）
 *
 * 上游用 v2 的 `@tauri-apps/api/tray` 在前端创建托盘图标；v1 没有 JS 托盘 API，
 * 托盘在 Rust 侧创建（`linux/src-tauri/src/native_ui.rs` 的 `build_tray`），
 * 前端只负责把偏好同步过去。
 *
 * 0.4.0 起 Rust 侧用 `SystemTrayHandle::destroy()` / `SystemTray::build()`
 * 实现了运行时销毁与重建，所以关掉开关会真的让图标消失，不再是空实现。
 */
let trayInitPromise: Promise<void> | null = null;

export function initializeTray(): Promise<void> {
  if (!trayInitPromise) {
    trayInitPromise = invoke('set_tray_activation_policy', { enabled: true })
      .then(() => undefined)
      .catch((error) => {
        console.error('Failed to initialize tray', error);
        trayInitPromise = null;
      });
  }

  return trayInitPromise;
}

export async function setTrayEnabled(enabled: boolean): Promise<void> {
  await invoke('set_tray_activation_policy', { enabled }).catch((error) => {
    console.error('Failed to update tray activation policy', error);
  });

  if (enabled) {
    await initializeTray();
  }
}
