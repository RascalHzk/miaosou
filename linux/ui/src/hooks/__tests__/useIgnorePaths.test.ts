import { act, renderHook, waitFor } from '@testing-library/react';
import { invoke } from '@tauri-apps/api/tauri';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { useIgnorePaths } from '../useIgnorePaths';

vi.mock('@tauri-apps/api/tauri', () => ({
  invoke: vi.fn(),
}));

const mockedInvoke = vi.mocked(invoke);

const STORAGE_KEY = 'cardinal.ignorePaths';
// 兜底表必须与 Rust 侧 index.rs::default_ignore_paths 保持一致；
// 运行时以 `get_default_ignore_paths` 返回值为准（这里只验证兜底常量）。
const EXPECTED_DEFAULT_IGNORE_PATHS = [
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
  '~/.cargo',
  '~/.yarn',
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

const flushEffects = async () => {
  await act(async () => {});
};

describe('useIgnorePaths', () => {
  beforeEach(() => {
    window.localStorage.clear();
    // 默认让后端命令失败（走兜底常量），个别用例再覆盖。
    mockedInvoke.mockRejectedValue(new Error('not in tauri'));
  });

  afterEach(() => {
    vi.restoreAllMocks();
    mockedInvoke.mockReset();
  });

  it('hydrates from stored values and filters invalid entries', async () => {
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify([' /tmp ', '', 42, '   ', '/var']));
    const setItemSpy = vi.spyOn(Storage.prototype, 'setItem');

    const { result } = renderHook(() => useIgnorePaths());

    expect(result.current.ignorePaths).toEqual(['/tmp', '/var']);

    await flushEffects();

    expect(setItemSpy).not.toHaveBeenCalled();
  });

  it('uses defaults and persists when no stored value exists', async () => {
    const setItemSpy = vi.spyOn(Storage.prototype, 'setItem');

    const { result } = renderHook(() => useIgnorePaths());

    // 顺序不作契约（Rust 侧返回顺序可能调整），只比较集合。
    expect([...result.current.ignorePaths].sort()).toEqual(
      [...EXPECTED_DEFAULT_IGNORE_PATHS].sort(),
    );
    expect([...result.current.defaultIgnorePaths].sort()).toEqual(
      [...EXPECTED_DEFAULT_IGNORE_PATHS].sort(),
    );

    await flushEffects();

    expect(setItemSpy).toHaveBeenCalledWith(
      STORAGE_KEY,
      JSON.stringify(result.current.ignorePaths),
    );
  });

  it('includes pseudo filesystems, caches and immutable system dirs in default ignore paths', () => {
    const { result } = renderHook(() => useIgnorePaths());

    expect(result.current.defaultIgnorePaths).toContain('/proc');
    expect(result.current.defaultIgnorePaths).toContain('/sys');
    expect(result.current.defaultIgnorePaths).toContain('/tmp');
    expect(result.current.defaultIgnorePaths).toContain('/var/log');
    expect(result.current.defaultIgnorePaths).toContain('/usr');
    expect(result.current.defaultIgnorePaths).toContain('/lib64');
    expect(result.current.defaultIgnorePaths).toContain('~/.cache');
    expect(result.current.defaultIgnorePaths).toContain('~/.cargo');
    expect(result.current.defaultIgnorePaths).toContain('~/.m2');
    expect(result.current.defaultIgnorePaths).toContain('~/.local/share/Trash');
  });

  it('keeps an empty stored array without writing defaults', async () => {
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify(['', '   ']));
    const setItemSpy = vi.spyOn(Storage.prototype, 'setItem');

    const { result } = renderHook(() => useIgnorePaths());

    expect(result.current.ignorePaths).toEqual([]);

    await flushEffects();

    expect(setItemSpy).not.toHaveBeenCalled();
  });

  it('cleans and persists updates', async () => {
    window.localStorage.setItem(STORAGE_KEY, JSON.stringify([]));
    const setItemSpy = vi.spyOn(Storage.prototype, 'setItem');

    const { result } = renderHook(() => useIgnorePaths());

    await flushEffects();

    act(() => {
      result.current.setIgnorePaths([' /tmp ', '', '/var', '   ']);
    });

    expect(result.current.ignorePaths).toEqual(['/tmp', '/var']);
    expect(setItemSpy).toHaveBeenCalledWith(STORAGE_KEY, JSON.stringify(['/tmp', '/var']));
  });

  it('falls back to defaults when stored JSON is invalid', async () => {
    const warnSpy = vi.spyOn(console, 'warn').mockImplementation(() => {});
    window.localStorage.setItem(STORAGE_KEY, '{');
    const setItemSpy = vi.spyOn(Storage.prototype, 'setItem');

    const { result } = renderHook(() => useIgnorePaths());

    expect(result.current.ignorePaths).toEqual(result.current.defaultIgnorePaths);

    await flushEffects();

    expect(setItemSpy).toHaveBeenCalledWith(
      STORAGE_KEY,
      JSON.stringify(result.current.defaultIgnorePaths),
    );
    warnSpy.mockRestore();
  });

  it('uses the backend default table when the command resolves', async () => {
    mockedInvoke.mockImplementation((command: string) => {
      if (command === 'get_default_ignore_paths') {
        return Promise.resolve(['/from-backend', '~/.config/miaosou']);
      }
      return Promise.reject(new Error('unexpected command'));
    });

    const { result } = renderHook(() => useIgnorePaths());

    await waitFor(() => {
      expect(result.current.defaultIgnorePaths).toEqual(['/from-backend', '~/.config/miaosou']);
    });
  });
});
