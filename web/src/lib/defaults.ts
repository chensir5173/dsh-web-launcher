import type { Config } from './types'

/** 与后端 src/config.rs 的 Default for Config 保持一致。 */
export const DEFAULT_CONFIG: Config = {
  profile: 'web',
  dshPath: null,
  host: null,
  port: null,
  noOpen: true,
  publicUrl: null,
  trustedHosts: [],
  tlsCert: null,
  tlsKey: null,
  extraArgs: [],
  autoStart: true,
  openWindowOnLaunch: true,
  windowMode: 'app',
  closeWindowAction: 'ask',
  keepDshOnExit: false,
  autoCheckLauncherUpdates: true,
  logBufferSize: 5000,
}

/** 默认 API 端口（后端默认 17800）。 */
export const DEFAULT_API_PORT = 17800
