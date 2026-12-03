import { useCallback, useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/tauri';
import { useStoredState } from './useStoredState';

const STORAGE_KEY = 'cardinal.ignorePaths';

/**
 * 平台默认忽略表由 Rust 侧提供（单一事实源）。
 *
 * 以前前端内置了一份副本，两份表随版本漂移，导致后端新增的规则
 * （`/var/lib/snapd`、`~/.config/miaosou` 等）在真实启动路径下从不生效：
 * 前端首次启动就把自己的表写进 localStorage，并作为显式 ignorePaths 下发，
 * 后端只有在列表为空时才回退到 `default_ignore_paths()`。
 *
 * 保留这份兜底常量仅用于两种场景：命令不可用（例如纯浏览器 vite dev），
 * 以及命令返回前的首帧渲染。
 */
const FALLBACK_IGNORE_PATHS = [
  '/proc',
  '/sys',
  '/dev',
  '/run',
  '/boot',
  '/lost+found',
  '/var/cache',
  '/var/lib/docker',
  '/var/lib/containers',
  '/var/lib/snapd',
  '/var/lib/flatpak',
  '/var/lib/systemd/coredump',
  '/var/log',
  '/var/tmp',
  '/snap',
  '/usr',
  '/lib',
  '/lib64',
  '/tmp',
  '~/.cache',
  '~/.npm',
  '~/.pnpm-store',
  '~/.yarn',
  '~/.cargo',
  '~/.rustup',
  '~/.m2',
  '~/.gradle',
  '~/.nuget',
  '~/.thumbnails',
  '~/.local/share/Trash',
  '~/.local/state',
  '~/.Trash',
  '~/.config/miaosou',
  '~/.dsh',
];

const cleanPaths = (next: string[]): string[] =>
  next.map((item) => item.trim()).filter((item) => item.length > 0);

export function useIgnorePaths() {
  const [defaultIgnorePaths, setDefaultIgnorePaths] = useState<string[]>(FALLBACK_IGNORE_PATHS);
  const [ignorePaths, setIgnorePathsState] = useStoredState<string[]>({
    key: STORAGE_KEY,
    defaultValue: FALLBACK_IGNORE_PATHS,
    read: (raw) => {
      const parsed = JSON.parse(raw);
      if (!Array.isArray(parsed)) return null;
      return cleanPaths(parsed.filter((item): item is string => typeof item === 'string'));
    },
    write: (value) => JSON.stringify(value),
    readErrorMessage: 'Unable to read saved ignore paths',
    writeErrorMessage: 'Unable to persist default ignore paths',
  });

  useEffect(() => {
    let cancelled = false;
    void (async () => {
      try {
        const resolved = await invoke<string[]>('get_default_ignore_paths');
        if (cancelled || !Array.isArray(resolved) || resolved.length === 0) {
          return;
        }
        setDefaultIgnorePaths(cleanPaths(resolved));
      } catch (error) {
        console.warn('Unable to resolve the platform default ignore paths', error);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, []);

  const setIgnorePaths = useCallback(
    (next: string[]) => {
      const cleaned = cleanPaths(next);
      setIgnorePathsState(cleaned);
    },
    [setIgnorePathsState],
  );

  return { ignorePaths, setIgnorePaths, defaultIgnorePaths };
}
