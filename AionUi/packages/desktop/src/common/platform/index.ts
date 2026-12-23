import fs from 'fs';
import path from 'path';
import {
  isIsolatedDesktopRuntime,
  resolveVerifiedIsolatedSubpath,
  resolveVerifiedIsolatedUserDataDir,
} from '@/process/utils/isolatedRuntime';
import type { IPlatformServices } from './IPlatformServices';
import { NodePlatformServices } from './NodePlatformServices';

let _services: IPlatformServices | null = null;

/**
 * Resolve the dev-mode app name for environment isolation.
 * Centralised so that every call-site stays in sync.
 */
export function getDevAppName(): string {
  const isMultiInstance = process.env.AIONUI_MULTI_INSTANCE === '1';
  return isMultiInstance ? 'AionUi-Dev-2' : 'AionUi-Dev';
}

export function registerPlatformServices(services: IPlatformServices): void {
  _services = services;
}

export function getPlatformServices(): IPlatformServices {
  if (!_services) {
    // In Electron, module-level code in initStorage.ts may execute before the
    // explicit registerPlatformServices(new ElectronPlatformServices()) call
    // because Rollup places the shared chunk require() ahead of side-effect
    // imports in the bundled output. Auto-register an inline implementation using
    // electron.app directly so that all platform API callers work regardless of
    // call order. This will be replaced by the proper ElectronPlatformServices
    // once registerPlatformServices() is called.
    if (process.versions?.electron) {
      // In Electron utility processes process.type === 'utility' and app is not
      // accessible. Fall back to NodePlatformServices (DATA_DIR is injected by
      // ElectronPlatformServices.fork so paths still resolve correctly).
      const processType = (process as NodeJS.Process & { type?: string }).type;
      if (processType !== 'browser') {
        _services = new NodePlatformServices();
      } else {
        // eslint-disable-next-line @typescript-eslint/no-require-imports
        const { app, net } = require('electron') as typeof import('electron');
        // Dev & isolated safety net: Rollup may load this chunk before configureChromium.ts runs.
        if (isIsolatedDesktopRuntime(process.env, process.argv)) {
          try {
            let realAppDataDir: string | undefined;
            let realHomeDir: string | undefined;
            let realTempDir: string | undefined;
            try {
              realAppDataDir = app.getPath('appData');
            } catch {
              realAppDataDir = undefined;
            }
            try {
              realHomeDir = app.getPath('home');
            } catch {
              realHomeDir = undefined;
            }
            try {
              realTempDir = app.getPath('temp');
            } catch {
              realTempDir = undefined;
            }
            const verifiedIsolatedDir = resolveVerifiedIsolatedUserDataDir({
              env: process.env,
              argv: process.argv,
              realAppDataDir,
              realHomeDir,
              realTempDir,
            });
            fs.mkdirSync(verifiedIsolatedDir, { recursive: true });
            app.setPath('userData', verifiedIsolatedDir);
            app.setPath('sessionData', verifiedIsolatedDir);
            const isolatedLogsDir = resolveVerifiedIsolatedSubpath(
              verifiedIsolatedDir,
              path.join(verifiedIsolatedDir, 'logs'),
              { label: 'isolatedLogsDir' }
            );
            fs.mkdirSync(isolatedLogsDir, { recursive: true });
            if (typeof app.setAppLogsPath === 'function') {
              app.setAppLogsPath(isolatedLogsDir);
            } else {
              app.setPath('logs', isolatedLogsDir);
            }
          } catch (error) {
            app.exit(1);
            throw error;
          }
        } else if (!app.isPackaged) {
          const devAppName = getDevAppName();
          app.setName(devAppName);
          app.setPath('userData', path.join(path.dirname(app.getPath('userData')), devAppName));
        }
        // Typed as IPlatformPaths so tsc enforces completeness: any new method
        // added to the interface will cause a compile error here if omitted below.
        const paths: import('./IPlatformServices').IPlatformPaths = {
          getDataDir: () => app.getPath('userData'),
          getTempDir: () => app.getPath('temp'),
          getHomeDir: () => app.getPath('home'),
          getLogsDir: () => {
            try {
              return app.getPath('logs');
            } catch {
              return path.join(app.getPath('userData'), 'logs');
            }
          },
          getAppPath: () => app.getAppPath(),
          isPackaged: () => app.isPackaged,
          getSystemPath: (name) => app.getPath(name),
          getName: () => app.getName(),
          getVersion: () => app.getVersion(),
          needsCliSafeSymlinks: () => process.platform === 'darwin',
        };
        _services = {
          paths,
          worker: {
            fork: () => {
              throw new Error('[Platform] Worker not available before registerPlatformServices()');
            },
          },
          power: { preventSleep: () => null, allowSleep: () => {}, preventDisplaySleep: () => null },
          notification: { send: () => {} },
          network: {
            fetch: (input: string | URL | Request, init?: RequestInit): Promise<Response> =>
              net.fetch(input instanceof URL ? input.toString() : input, init),
          },
        };
      }
    } else {
      throw new Error(
        '[Platform] Services not registered. Call registerPlatformServices() before using platform APIs.'
      );
    }
  }
  return _services;
}

export type {
  IPlatformServices,
  IPlatformPaths,
  IWorkerProcess,
  IWorkerProcessFactory,
  IPowerManager,
  INotificationService,
  INetworkService,
} from './IPlatformServices';
