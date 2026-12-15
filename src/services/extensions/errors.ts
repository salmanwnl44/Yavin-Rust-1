/** What went wrong with an extension (IDE-07): typed, and always naming the extension. */
export type ExtensionErrorCode =
  | "InvalidManifest"
  | "DuplicateExtension"
  | "UnknownExtension"
  | "Disabled"
  /** Its files are being removed: there will be nothing to load (FEXT-3.2). */
  | "Uninstalling"
  | "DuplicateCommand"
  | "DuplicateSetting"
  | "DuplicateView"
  | "ShortcutTaken"
  | "UnknownCommand"
  | "NotOwned"
  | "TrustRequired"
  | "UnsupportedRuntime"
  | "ActivationFailed"
  | "CommandFailed"
  | "ViewFailed"
  | "DisposeFailed"
  | "StorageCorrupt"
  | "StorageLimit"
  | "StorageReadOnly"
  | "HostDisposed"
  | "HostUnavailable"
  /** Extension code runs only in Yavin's OS sandbox, which could not be set up (EXT-10). */
  | "SandboxUnavailable"
  | "HostCrashed"
  | "HostCrashedRepeatedly"
  | "DependencyFailed"
  | "Timeout"
  | "Cancelled"
  | "NotRequested"
  | "PermissionDenied";

export class ExtensionError extends Error {
  readonly code: ExtensionErrorCode;
  /** The extension it concerns (`publisher.name`), or null when there is none yet. */
  readonly extensionId: string | null;
  constructor(code: ExtensionErrorCode, extensionId: string | null, message: string) {
    super(message);
    this.name = "ExtensionError";
    this.code = code;
    this.extensionId = extensionId;
  }
}
