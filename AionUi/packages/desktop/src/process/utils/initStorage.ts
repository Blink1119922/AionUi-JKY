/**
 * @license
 * Copyright 2025 AionUi (aionui.com)
 * SPDX-License-Identifier: Apache-2.0
 */

import { mkdirSync as _mkdirSync, existsSync, readdirSync, readFileSync } from 'fs';
import fs from 'fs/promises';
import path from 'path';
import { getPlatformServices } from '@/common/platform';
import { application } from '@/common/adapter/ipcBridge';
import type { TMessage } from '@/common/chat/chatLib';
import type {
  IChatConversationRefer,
  IEnvStorageRefer,
  ILegacyConfigStorageRefer,
  TChatConversation,
  TProviderWithModel,
} from '@/common/config/storage';
import { ConfigStorage, EnvStorage } from '@/common/config/storage';
import {
  copyDirectoryRecursively,
  ensureDirectory,
  getConfigPath,
  getDataPath,
  getTempPath,
  hasElectronAppPath,
  verifyDirectoryFiles,
} from './utils';
import { runLegacyDatabaseMigrations } from '@process/services/database/runLegacyDatabaseMigrations';
import { BUILTIN_IMAGE_GEN_ID } from '../resources/builtinMcp/constants';
import {
  isIsolatedDesktopRuntime,
  isStrictlyWithinDirectory,
  readVerifiedIsolatedFile,
  readVerifiedIsolatedFileSync,
  resolveVerifiedIsolatedSubpath,
  resolveVerifiedIsolatedUserDataDir,
  sanitizeIsolatedDirConfigWithinRoot,
  tryResolveVerifiedIsolatedUserDataDir,
  unlinkVerifiedIsolatedFile,
  writeVerifiedIsolatedFile,
} from './isolatedRuntime';
// Platform and architecture types (moved from deleted updateConfig)
type PlatformType = 'win32' | 'darwin' | 'linux';
type ArchitectureType = 'x64' | 'arm64' | 'ia32' | 'arm';

const nodePath = path;

const STORAGE_PATH = {
  config: 'aionui-config.txt',
  chatMessage: 'aionui-chat-message.txt',
  chat: 'aionui-chat.txt',
  env: '.aionui-env',
  assistants: 'assistants',
  skills: 'skills',
  cronSkills: 'cron-skills',
};

/** Legacy builtin-skills cache directory, cleaned up at startup after the
 * backend took ownership of the corpus. */
const LEGACY_BUILTIN_SKILLS_DIR = 'builtin-skills';

const getHomePage = getConfigPath;

const mkdirSync = (path: string) => {
  return _mkdirSync(path, { recursive: true });
};

/**
 * 迁移老版本数据从temp目录到userData/config目录
 */
const migrateLegacyData = async () => {
  const oldDir = getTempPath(); // 老的temp目录
  const newDir = getConfigPath(); // 新的userData/config目录

  try {
    // 检查新目录是否为空（不存在或者存在但无内容）
    const isNewDirEmpty =
      !existsSync(newDir) ||
      (() => {
        try {
          return existsSync(newDir) && readdirSync(newDir).length === 0;
        } catch (error) {
          console.warn('[AionUi] Warning: Could not read new directory during migration check:', error);
          return false; // 假设非空以避免迁移覆盖
        }
      })();

    // 检查迁移条件：老目录存在且新目录为空
    if (existsSync(oldDir) && isNewDirEmpty) {
      // 创建目标目录
      mkdirSync(newDir);

      // 复制所有文件和文件夹
      await copyDirectoryRecursively(oldDir, newDir);

      // 验证迁移是否成功
      const isVerified = await verifyDirectoryFiles(oldDir, newDir);
      if (isVerified) {
        // 确保不会删除相同的目录
        if (path.resolve(oldDir) !== path.resolve(newDir)) {
          try {
            await fs.rm(oldDir, { recursive: true });
          } catch (cleanupError) {
            console.warn('[AionUi] 原目录清理失败，请手动删除:', oldDir, cleanupError);
          }
        }
      }

      return true;
    }
  } catch (error) {
    console.error('[AionUi] 数据迁移失败:', error);
  }

  return false;
};

const verifyIsolatedStoragePath = (candidatePath: string, label: string): string => {
  const verifiedRoot = tryResolveVerifiedIsolatedUserDataDir();
  return verifiedRoot ? resolveVerifiedIsolatedSubpath(verifiedRoot, candidatePath, { label }) : candidatePath;
};

const writeStorageFile = async (filePath: string, data: string) => {
  const verifiedRoot = tryResolveVerifiedIsolatedUserDataDir();
  if (verifiedRoot) {
    await writeVerifiedIsolatedFile(verifiedRoot, filePath, data, { label: 'storageWriteFile' });
    return;
  }
  // Ensure parent directory exists to prevent ENOENT on first write
  const dir = nodePath.dirname(filePath);
  await fs.mkdir(dir, { recursive: true });
  return fs.writeFile(filePath, data);
};

/**
 * In-memory JSON store backed by a file on disk.
 *
 * Data is loaded once (synchronously on first access) and kept in memory.
 * - `get` / `getSync` read from the in-memory cache (microseconds).
 * - `set` / `remove` / `clear` update the cache first, then persist to disk.
 * - Disk writes are serialized via a simple promise chain to prevent corruption.
 *
 * The on-disk format stays base64(encodeURIComponent(JSON)) for backward compat.
 */
const JsonFileBuilder = <S extends object = Record<string, unknown>>(filePath: string) => {
  // -- encoding helpers (unchanged, keeps backward compat) --
  const encode = (data: unknown) => btoa(encodeURIComponent(String(data)));
  const decode = (base64: string) => decodeURIComponent(atob(base64));

  // -- in-memory cache --
  let cache: S | null = null;
  let mutationSeq = 0;

  const loadSync = (): S => {
    const verifiedRoot = tryResolveVerifiedIsolatedUserDataDir();
    const isolatedData = verifiedRoot
      ? readVerifiedIsolatedFileSync(verifiedRoot, filePath, { label: 'storageReadFile' })
      : null;
    try {
      const raw = (verifiedRoot ? isolatedData : readFileSync(filePath))?.toString('utf8');
      if (!raw || raw.trim() === '') return {} as S;
      const decoded = decode(raw);
      if (!decoded || decoded.trim() === '') return {} as S;
      const parsed = JSON.parse(decoded) as S;
      if (filePath.includes('chat.txt') && Object.keys(parsed).length === 0) {
        console.warn(`[Storage] Chat history file appears to be empty: ${filePath}`);
      }
      return parsed;
    } catch {
      return {} as S;
    }
  };

  const ensureLoaded = (): S => {
    if (cache === null) {
      cache = loadSync();
    }
    return cache;
  };

  // -- serialized disk persistence --
  let writeChain: Promise<unknown> = Promise.resolve();

  const persist = (): Promise<S> => {
    const data = cache ?? ({} as S);
    const encoded = encode(JSON.stringify(data));
    const seq = ++mutationSeq;
    // Write once, branch the promise: writeChain stays resolved (so one
    // failure doesn't block subsequent writes), callers get the real error.
    const writeOp = writeChain.then(() => writeStorageFile(filePath, encoded));
    writeChain = writeOp.catch(() => {});
    return writeOp.then(
      () => data,
      (err) => {
        if (mutationSeq === seq) cache = null;
        console.error(`[Storage] Failed to persist ${filePath}:`, err);
        throw err;
      }
    );
  };

  // -- public API (same shape as before) --
  const toJson = async (): Promise<S> => ensureLoaded();

  const setJson = async (data: S): Promise<S> => {
    cache = data;
    return persist();
  };

  const toJsonSync = (): S => ensureLoaded();

  return {
    toJson,
    setJson,
    toJsonSync,
    async set<K extends keyof S>(key: K, value: Awaited<S>[K]): Promise<Awaited<S>[K]> {
      const data = ensureLoaded();
      data[key] = value;
      await persist();
      return value;
    },
    async get<K extends keyof S>(key: K): Promise<Awaited<S>[K]> {
      return ensureLoaded()[key] as Awaited<S>[K];
    },
    async remove<K extends keyof S>(key: K) {
      const data = ensureLoaded();
      delete data[key];
      return persist();
    },
    clear() {
      cache = {} as S;
      return persist();
    },
    getSync<K extends keyof S>(key: K): S[K] {
      return ensureLoaded()[key];
    },
    update<K extends keyof S>(key: K, updateFn: (value: S[K], data: S) => Promise<S[K]>) {
      const data = ensureLoaded();
      return updateFn(data[key], data).then((value) => {
        ensureLoaded()[key] = value;
        return persist();
      });
    },
    backup(fullName: string) {
      const seqAtEnqueue = mutationSeq;
      // Verify the source and destination when the backup reaches the front of the queue.
      const doCopy = async () => {
        const verifiedRoot = tryResolveVerifiedIsolatedUserDataDir();
        if (verifiedRoot) {
          const source = await readVerifiedIsolatedFile(verifiedRoot, filePath, {
            label: 'storageBackupSource',
          });
          if (!source) throw new Error(`[Storage] Backup source is missing: ${filePath}`);
          const target = resolveVerifiedIsolatedSubpath(verifiedRoot, fullName, { label: 'storageBackupTarget' });
          if (path.relative(source.path, target) === '') {
            throw new Error(`[Isolation] Backup target is the source file: ${filePath}`);
          }
          await writeVerifiedIsolatedFile(verifiedRoot, target, source.data, {
            label: 'storageBackupTarget',
          });
          await unlinkVerifiedIsolatedFile(verifiedRoot, source.path, {
            label: 'storageBackupSource:unlink',
            expectedDev: source.dev,
            expectedIno: source.ino,
          });
          return;
        }

        const dir = nodePath.dirname(fullName);
        if (!existsSync(dir)) {
          mkdirSync(dir);
        }
        await fs.copyFile(filePath, fullName);
        await fs.rm(filePath, { recursive: true });
      };
      const backupOp = writeChain.then(doCopy).then(() => {
        // A later mutation already owns the cache and will be written next.
        if (mutationSeq === seqAtEnqueue) cache = null;
      });
      writeChain = backupOp.catch(() => {});
      return backupOp.catch((err) => {
        console.error(`[Storage] Backup failed:`, err);
        throw err;
      });
    },
  };
};

const defaultConfigDir = verifyIsolatedStoragePath(getHomePage(), 'defaultConfigDir');
const envFilePath = verifyIsolatedStoragePath(path.join(defaultConfigDir, STORAGE_PATH.env), 'envFile');
const envFile = JsonFileBuilder<IEnvStorageRefer>(envFilePath);

const rawDirConfig = envFile.getSync('aionui.dir');
const dirConfig = isIsolatedDesktopRuntime(process.env, process.argv)
  ? sanitizeIsolatedDirConfigWithinRoot(
      rawDirConfig,
      resolveVerifiedIsolatedUserDataDir({
        env: process.env,
        argv: process.argv,
      })
    )
  : rawDirConfig;

const cacheDir = verifyIsolatedStoragePath(dirConfig?.cacheDir || defaultConfigDir, 'cacheDir');

const configFile = JsonFileBuilder<ILegacyConfigStorageRefer>(
  verifyIsolatedStoragePath(path.join(cacheDir, STORAGE_PATH.config), 'configFile')
);
type ConversationHistoryData = Record<string, TMessage[]>;

const _chatMessageFile = JsonFileBuilder<ConversationHistoryData>(
  verifyIsolatedStoragePath(path.join(cacheDir, STORAGE_PATH.chatMessage), 'chatMessageFile')
);
const _chatFile = JsonFileBuilder<IChatConversationRefer>(
  verifyIsolatedStoragePath(path.join(cacheDir, STORAGE_PATH.chat), 'chatFile')
);

const chatFile = _chatFile;

const conversationHistoryProxy = (options: typeof _chatMessageFile, dir: string) => {
  const historyDir = path.resolve(dir, 'aionui-chat-history');
  const backupDir = path.join(historyDir, 'backup');
  const stores = new Map<string, ReturnType<typeof JsonFileBuilder<TMessage[]>>>();

  const resolveHistoryFile = (parent: string, fileName: string, label: string): string => {
    const filePath = path.join(parent, fileName);
    const verifiedRoot = tryResolveVerifiedIsolatedUserDataDir();
    if (!verifiedRoot) return filePath;
    if (!isStrictlyWithinDirectory(filePath, parent)) {
      throw new Error(`[Isolation] ${label} escapes the conversation history directory: ${filePath}`);
    }
    const verifiedPath = resolveVerifiedIsolatedSubpath(verifiedRoot, filePath, { label });
    if (!isStrictlyWithinDirectory(verifiedPath, parent)) {
      throw new Error(`[Isolation] ${label} escapes the conversation history directory: ${verifiedPath}`);
    }
    return verifiedPath;
  };

  const buildMessageListStorage = (conversationId: string) => {
    const filePath = resolveHistoryFile(historyDir, `${conversationId}.txt`, 'chatHistoryFile');
    const key = process.platform === 'win32' ? filePath.toLowerCase() : filePath;
    let store = stores.get(key);
    if (!store) {
      store = JsonFileBuilder<TMessage[]>(filePath);
      stores.set(key, store);
    }
    return store;
  };

  return {
    ...options,
    async set(key: string, data: TMessage[]) {
      return buildMessageListStorage(key).setJson(data);
    },
    async get(key: string): Promise<TMessage[]> {
      const data = await buildMessageListStorage(key).toJson();
      if (Array.isArray(data)) return data;
      return [];
    },
    async backup(conversationId: string) {
      const storage = buildMessageListStorage(conversationId);
      const backupPath = resolveHistoryFile(backupDir, `${conversationId}_${Date.now()}.txt`, 'chatHistoryBackupFile');
      return storage.backup(backupPath);
    },
  };
};

const chatMessageFile = conversationHistoryProxy(_chatMessageFile, cacheDir);

/**
 * 获取助手规则目录路径
 * Get assistant rules directory path
 */
const getAssistantsDir = () => {
  return path.join(cacheDir, STORAGE_PATH.assistants);
};

/**
 * 获取技能脚本目录路径
 * Get skills scripts directory path
 */
const getSkillsDir = () => {
  return path.join(cacheDir, STORAGE_PATH.skills);
};

/**
 * Get the directory for per-cron-job SKILL.md files.
 * Each cron job gets its own subdirectory: {cronSkillsDir}/{job_id}/SKILL.md
 */
const getCronSkillsDir = () => {
  return path.join(cacheDir, STORAGE_PATH.cronSkills);
};

/**
 * Best-effort cleanup of the legacy `{cacheDir}/builtin-skills/` directory
 * left behind by versions prior to the backend taking ownership of the skill
 * corpus. Failures are swallowed — at worst a stale copy lingers on disk.
 */
const cleanupLegacyBuiltinSkillsDir = () => {
  const legacyDir = verifyIsolatedStoragePath(path.join(cacheDir, LEGACY_BUILTIN_SKILLS_DIR), 'legacyBuiltinSkillsDir');
  if (!existsSync(legacyDir)) return;
  fs.rm(legacyDir, { recursive: true, force: true })
    .then(() => console.log('[AionUi] Cleaned up legacy builtin-skills cache'))
    .catch(() => {
      /* swallow — cleanup is not critical */
    });
};

/**
 * Ensure user-facing config directories exist. Built-in assistant rules and
 * skill files are now owned by the backend (see
 * `crates/aionui-app/assets/builtin-assistants/` and
 * `crates/aionui-app/assets/builtin-skills/`) — neither is synced from
 * renderer resources anymore.
 */
const ensureAssistantDirs = async (): Promise<void> => {
  const assistantsDir = verifyIsolatedStoragePath(getAssistantsDir(), 'assistantsDir');
  const userSkillsDir = verifyIsolatedStoragePath(getSkillsDir(), 'skillsDir');

  if (!existsSync(userSkillsDir)) mkdirSync(userSkillsDir);

  const cronSkillsDir = verifyIsolatedStoragePath(getCronSkillsDir(), 'cronSkillsDir');
  if (!existsSync(cronSkillsDir)) mkdirSync(cronSkillsDir);

  if (!existsSync(assistantsDir)) mkdirSync(assistantsDir);
};

const getBuiltinMcpBaseDir = (): string => {
  const mainModuleDir =
    typeof require !== 'undefined' && require.main?.filename ? path.dirname(require.main.filename) : __dirname;
  const baseDir = path.basename(mainModuleDir) === 'chunks' ? path.dirname(mainModuleDir) : mainModuleDir;
  // In packaged mode the main bundle lives inside app.asar, but external node
  // processes cannot read files from ASAR archives. Redirect to the unpacked copy.
  if (getPlatformServices().paths.isPackaged()) {
    return baseDir.replace('app.asar', 'app.asar.unpacked');
  }
  return baseDir;
};

/**
 * Resolve the path to a built-in MCP server entry script.
 * In development the file lives next to the main process bundle (out/main/);
 * in production it's inside the packaged app.
 */
const getBuiltinMcpScriptPath = (scriptName: string): string => {
  // initStorage may itself be code-split into out/main/chunks/.
  // Built-in MCP entry files are emitted next to the main entry in out/main/.
  return path.resolve(getBuiltinMcpBaseDir(), `${scriptName}.js`);
};

const initStorage = async () => {
  const t0 = performance.now();
  const mark = (label: string) => console.log(`[AionUi:init] ${label} +${Math.round(performance.now() - t0)}ms`);
  mark('start');

  // 1. 先执行数据迁移（隔离运行态跳过，绝不复制或递归删除外部 temp/aionui 目录）
  if (!isIsolatedDesktopRuntime(process.env, process.argv)) {
    await migrateLegacyData();
    mark('1. migrateLegacyData');
  } else {
    const verifiedIsolatedRoot = resolveVerifiedIsolatedUserDataDir({
      env: process.env,
      argv: process.argv,
    });
    const verifiedInitConfigDir = resolveVerifiedIsolatedSubpath(verifiedIsolatedRoot, getHomePage(), {
      label: 'defaultConfigDir',
    });
    resolveVerifiedIsolatedSubpath(verifiedIsolatedRoot, path.join(verifiedInitConfigDir, STORAGE_PATH.env), {
      label: 'envFile',
    });
    sanitizeIsolatedDirConfigWithinRoot(envFile.getSync('aionui.dir'), verifiedIsolatedRoot);
    mark('1. migrateLegacyData skipped in isolated runtime');
  }

  // 2. 创建必要的目录（迁移后再创建，确保迁移能正常进行）
  // Use ensureDirectory to handle cases where a regular file blocks the path (#841)
  ensureDirectory(verifyIsolatedStoragePath(getHomePage(), 'defaultConfigDir'));
  ensureDirectory(verifyIsolatedStoragePath(getDataPath(), 'defaultDataDir'));

  // 3. 初始化存储系统
  ConfigStorage.interceptor(configFile);
  EnvStorage.interceptor(envFile);
  mark('3. storage interceptors');

  mark('4. MCP config initialization skipped');

  // 5. Ensure assistant-related directories exist. Built-in assistant records
  //    now live in the backend SQLite catalog (see aionui-assistant crate) and
  //    are no longer seeded into ConfigStorage. User-authored rule md files
  //    continue to live under `{cacheDir}/assistants/` until the one-shot
  //    migration (T3b) imports them into the backend.
  try {
    await ensureAssistantDirs();
    mark('5. ensureAssistantDirs');
  } catch (error) {
    console.error('[AionUi] Failed to ensure assistant dirs:', error);
  }

  // 5b. Best-effort cleanup of the legacy builtin-skills cache left behind
  //     before the backend took ownership of the corpus.
  cleanupLegacyBuiltinSkillsDir();
  mark('5b. legacyBuiltinSkillsCleanup');

  // 6. Backend only understands the v26-era schema baseline. Older desktop
  //    users may still have a pre-v26 Electron-managed catalog, so we upgrade
  //    that file here, close it, and only then allow the backend to start.
  const legacyDbMigration = await runLegacyDatabaseMigrations();
  const repaired = legacyDbMigration.handoffRepair.repairedColumns.length;
  if (legacyDbMigration.skipped) {
    mark('6. legacyDbMigrations skipped');
  } else if (legacyDbMigration.migrated) {
    mark(
      `6. legacyDbMigrations v${legacyDbMigration.fromVersion}->v${legacyDbMigration.toVersion} handoffRepair=${repaired}`
    );
  } else {
    mark(`6. legacyDbMigrations noop(v${legacyDbMigration.fromVersion}) handoffRepair=${repaired}`);
  }

  if (hasElectronAppPath()) {
    application.systemInfo.provider(() => {
      return Promise.resolve(getSystemDir());
    });
  }
  mark('done');
};

export const ProcessConfig = configFile;

export const ProcessChat = chatFile;

export const ProcessChatMessage = chatMessageFile;

export const ProcessEnv = envFile;

export const getSystemDir = () => {
  // electron-log writes to the platform-standard logs directory
  let effectiveCacheDir = cacheDir;
  let logDir = dirConfig?.logDir || getPlatformServices().paths.getLogsDir();
  let workDir = dirConfig?.workDir || getDataPath();

  if (isIsolatedDesktopRuntime(process.env, process.argv)) {
    const verifiedIsolatedRoot = resolveVerifiedIsolatedUserDataDir({
      env: process.env,
      argv: process.argv,
    });
    const sanitized = sanitizeIsolatedDirConfigWithinRoot(
      { cacheDir: effectiveCacheDir, workDir, logDir },
      verifiedIsolatedRoot
    );
    effectiveCacheDir = sanitized.cacheDir ?? effectiveCacheDir;
    workDir = sanitized.workDir ?? workDir;
    logDir = sanitized.logDir ?? logDir;
  }

  return {
    cacheDir: effectiveCacheDir,
    // getDataPath() returns CLI-safe path (symlink on macOS) to avoid spaces
    // getDataPath() 返回 CLI 安全路径（macOS 上的符号链接）以避免空格问题
    workDir,
    logDir,
    platform: process.platform as PlatformType,
    arch: process.arch as ArchitectureType,
  };
};

/**
 * 获取助手规则目录路径（供其他模块使用）
 * Get assistant rules directory path (for use by other modules)
 */
export { getAssistantsDir, getSkillsDir, getCronSkillsDir, BUILTIN_IMAGE_GEN_ID, getBuiltinMcpScriptPath };

export default initStorage;
