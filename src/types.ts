import type { DocumentStatus } from "./services/documents.ts";

export interface FileNode {
  name: string;
  path: string;
  is_dir: boolean;
  size?: number;
  modified?: number | null;
  readonly?: boolean;
  /** For a directory, `null`/`undefined` means not loaded yet; `[]` means empty. */
  children?: FileNode[] | null;
  /** For a directory whose listing failed (and so has no children): why. */
  loadError?: string;
  /**
   * What the entry actually is (WS-7.2). `is_dir` answers "does this behave like a folder",
   * which for a directory link is yes; this answers "what is it".
   *
   * Optional because a `FileNode` can also come from a persisted session written before this
   * existed. Absent means an ordinary file or folder, which grants nothing.
   */
  kind?: "file" | "directory" | "link";
  /** Present only when `kind` is `"link"`. */
  linkTarget?: {
    kind: "file" | "directory" | "missing";
    /** False for a link out of the workspace: listed, greyed, and never followed. */
    insideWorkspace: boolean;
  };
}

export interface RecentFile {
  name: string;
  path: string;
}

/** A tab as the editor strip stores it: which document, in which place. */
export interface OpenTab extends RecentFile {
  id: string;
}

/** A tab as it is drawn, with what its document says about itself (never stored twice). */
export interface EditorTab extends OpenTab {
  dirty: boolean;
  status?: DocumentStatus;
  /**
   * ED-2.1: this file is not inside the folder that is open, so the Explorer, Reveal and Source
   * Control have nothing to say about it and a save goes somewhere the tabs beside it do not.
   * Marked on the tab because it is otherwise indistinguishable from the rest.
   */
  outside?: boolean;
}
