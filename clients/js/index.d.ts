export interface OpenOptions {
  /** Keep the preview that is open and add another window instead of replacing it. Default false. */
  newWindow?: boolean;
  /** Open pinned: it stays until closed. Default false. */
  pin?: boolean;
  /** Start the app when it is not running. Default true. */
  startIfNeeded?: boolean;
  /** Milliseconds to wait for the app to start and answer. Default 10000. */
  timeout?: number;
  /** The app's executable. Default: PREVIEWER_EXE, the place recorded by the last run, the PATH. */
  exe?: string;
}

export interface AppInfo {
  /** The app's version. */
  app: string;
  pid: number;
}

export type PreviewerErrorCode =
  | 'invalid_path'
  | 'not_found'
  | 'unreadable'
  | 'not_running'
  | 'start_failed'
  | 'timeout'
  | 'connection'
  | 'protocol'
  | 'unauthorized'
  | 'unsupported_version'
  | 'bad_request'
  | 'busy'
  | 'internal';

export class PreviewerError extends Error {
  code: PreviewerErrorCode;
  path?: string;
  cause?: unknown;
}

/** Show a file or folder in the previewer (starts it when needed). */
export function open(filePath: string | URL, options?: OpenOptions): Promise<AppInfo>;
/** Is the app running? Rejects with code 'not_running' when it is not. Never starts it. */
export function ping(): Promise<AppInfo>;
/** Close the current preview (unless the user pinned it). Never starts the app. */
export function close(): Promise<void>;
/** Where the endpoint file is. */
export function endpointFile(): string | null;
