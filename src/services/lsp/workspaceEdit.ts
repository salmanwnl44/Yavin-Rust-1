import type { DocumentService, TextDocument } from "../documents.ts";
import { isEqualOrAncestor, resourceId } from "../resource.ts";
import type { ResourceUri } from "../resource.ts";
import { applyTextEdits, OverlappingEditsError, rangesOf } from "./positions.ts";
import type { TextRange } from "./positions.ts";
import type { PositionEncoding } from "./positions.ts";
import type { CreateFile, DeleteFile, RenameFile, TextEdit, WorkspaceEdit } from "./protocol.ts";
import { fromLspUri, lspPath, lspResourceId } from "./uris.ts";

/**
 * Applying a WorkspaceEdit -- a rename, a quick fix, a server's own `workspace/applyEdit`, and
 * later AI changes and refactorings -- the one way Yavin does it.
 *
 * ```text
 * WorkspaceEdit -> check everything -> DocumentService.edit (text)      -> Module 03/04 on save
 *                                    -> host create/rename/delete file   -> Module 03/04 operations
 * ```
 *
 * Nothing here writes a file. Text edits land in the documents -- opened for the purpose when
 * they were not open -- as ordinary edits: dirty until saved, and undoable in their editors.
 * Files are created, renamed and deleted through the host's operations, which are the same
 * guarded Module 03 operations the Explorer uses.
 *
 * The operations are taken in the order the server gave them, as the protocol requires, so a
 * text edit addressed to a file an earlier operation renamed into is resolved to the document
 * that moves there and is planned like any other.
 *
 * Everything is checked before anything is changed: every target resolves, every versioned
 * document is still at that version, no target is read-only, no edits overlap. One failure
 * refuses the whole edit (the protocol's "abort" failure handling). Because each document's new
 * text is its whole text, computed before the files that were not open could be opened, every
 * planned document's version is compared again before the first of it is applied: a document the
 * user typed in while that was going on refuses the edit rather than losing the typing. A file
 * operation that fails after text edits were made stops there, and says what was done.
 *
 * When `within` is given (WS18), every file an edit touches must be inside one of those folders --
 * the scope of the server that produced the edit. A language server rooted at one workspace folder
 * cannot rewrite, create, rename or delete a resource outside it: an edit that tries is refused
 * whole, changing nothing. URIs that are not files (`untitled:`) cannot reach the disk and are not
 * constrained. Edits made by Yavin itself (no `within`) are not restricted.
 */

export interface WorkspaceEditHost {
  documents: DocumentService;
  /** Whether a document may be edited (a file read-only on disk may not, unless unlocked). */
  canEdit(doc: TextDocument): boolean;
  /** The open document for a URI that is not a file (`untitled:`), if any. */
  documentForUri?(uri: string): TextDocument | undefined;
  /** Opens a file that is not open yet, as a document to edit. */
  open(path: string): Promise<TextDocument>;
  /** Documents this edit changed that are not shown, so they can be (they are now unsaved). */
  reveal?(docs: readonly TextDocument[]): void;
  createFile(path: string, options: CreateFile["options"]): Promise<void>;
  renameFile(from: string, to: string, options: RenameFile["options"]): Promise<void>;
  deleteFile(path: string, options: DeleteFile["options"]): Promise<void>;
}

export interface WorkspaceEditResult {
  applied: boolean;
  failureReason?: string;
  /** Which change was refused, where one of them is to blame: its place in the edit. */
  failedChange?: number;
  /** Documents whose text changed. */
  changed: string[];
}

type Operation =
  | { kind: "text"; uri: string; version: number | null; edits: TextEdit[] }
  | CreateFile
  | RenameFile
  | DeleteFile;

/** The edit as an ordered list of operations, however the server spelled it. */
function operationsOf(edit: WorkspaceEdit): Operation[] {
  if (edit.documentChanges)
    return edit.documentChanges.map((change) =>
      "kind" in change
        ? change
        : {
            kind: "text" as const,
            uri: change.textDocument.uri,
            version: change.textDocument.version,
            edits: change.edits,
          },
    );
  return Object.entries(edit.changes ?? {}).map(([uri, edits]) => ({
    kind: "text" as const,
    uri,
    version: null,
    edits,
  }));
}

export async function applyWorkspaceEdit(
  edit: WorkspaceEdit,
  host: WorkspaceEditHost,
  encoding: PositionEncoding = "utf-16",
  options: { within?: readonly ResourceUri[] } = {},
): Promise<WorkspaceEditResult> {
  const operations = operationsOf(edit);
  /** Documents opened only to check this edit; a refusal closes them again. */
  const opened: TextDocument[] = [];
  const refuse = (failureReason: string, failedChange?: number): WorkspaceEditResult => {
    for (const doc of opened)
      if (host.documents.get(doc.key) && !doc.dirty) host.documents.close(doc.key);
    return {
      applied: false,
      failureReason,
      changed: [],
      ...(failedChange === undefined ? {} : { failedChange }),
    };
  };
  const find = (uri: string) => {
    const resource = fromLspUri(uri);
    if (!resource) return host.documentForUri?.(uri);
    const id = resourceId(resource);
    return host.documents.all().find((doc) => doc.uri && resourceId(doc.uri) === id);
  };

  // --- Scope: a server's edit may touch only resources inside its workspace (WS18) ----------
  const roots = options.within;
  if (roots && roots.length) {
    const outside = (uri: string): boolean => {
      const resource = fromLspUri(uri);
      // Not a file (an `untitled:` document): it cannot reach the disk, so it is not constrained.
      if (!resource) return false;
      return !roots.some((root) => isEqualOrAncestor(root, resource));
    };
    for (const [index, operation] of operations.entries()) {
      const uris =
        operation.kind === "rename" ? [operation.oldUri, operation.newUri] : [operation.uri];
      for (const uri of uris)
        if (outside(uri)) return refuse(`${lspPath(uri) ?? uri} is outside the workspace.`, index);
    }
  }

  /**
   * Where the text of a resource this edit creates or renames into is before the edit runs: the
   * resource it is renamed from, or null when the edit makes it from nothing. Filled in as the
   * operations are walked, so it holds only the ones before the operation being resolved -- a
   * WorkspaceEdit's operations apply in order, and a file is only renamed once it has been.
   */
  const sourceOf = new Map<string, string | null>();
  /** The resource whose text a URI names at this point in the edit, following those renames. */
  const trace = (uri: string): { uri: string; created: boolean } => {
    const seen = new Set<string>();
    let at = uri;
    while (true) {
      const id = lspResourceId(at);
      if (!id || seen.has(id) || !sourceOf.has(id)) return { uri: at, created: false };
      seen.add(id);
      const from = sourceOf.get(id) ?? null;
      if (from === null) return { uri: at, created: true };
      at = from;
    }
  };

  /** One thing to do, in the order the server gave; resolved and checked before any of it runs. */
  type Step =
    | { kind: "operation"; operation: CreateFile | RenameFile | DeleteFile }
    | { kind: "document"; doc: TextDocument }
    | { kind: "fresh"; path: string; edits: TextEdit[] };

  // --- Resolve and check everything, in order ----------------------------------------------
  /** Each document's text once this edit is applied, and the version it was computed from. */
  const planned = new Map<
    TextDocument,
    {
      version: number;
      text: string;
      /**
       * The change as ranges, when it can be expressed that way (ED-15.1) -- which is when this
       * document has exactly one operation. A second operation is measured against the result of
       * the first, not against the text these offsets refer to, and composing the two correctly
       * is more than the saving is worth: `null` means the whole text is applied instead, which
       * is what every edit did before.
       *
       * One operation per document is what a rename, a code action and a formatting edit all
       * send, so this is the ordinary path and not a special case.
       */
      ranges: TextRange[] | null;
    }
  >();
  const steps: Step[] = [];
  for (const [index, operation] of operations.entries()) {
    if (operation.kind !== "text") {
      const uris =
        operation.kind === "rename" ? [operation.oldUri, operation.newUri] : [operation.uri];
      for (const uri of uris)
        if (!lspPath(uri)) return refuse(`Cannot change ${uri}: not a file.`, index);
      if (operation.kind !== "create") {
        const doc = find(operation.kind === "rename" ? operation.oldUri : operation.uri);
        if (doc && !host.canEdit(doc)) return refuse(`${doc.name} is read-only.`, index);
        if (doc?.dirty && operation.kind === "delete")
          return refuse(`${doc.name} has unsaved changes; it is not deleted.`, index);
      }
      if (operation.kind === "create") sourceOf.set(lspResourceId(operation.uri)!, null);
      else if (operation.kind === "rename")
        sourceOf.set(lspResourceId(operation.newUri)!, operation.oldUri);
      steps.push({ kind: "operation", operation });
      continue;
    }
    const target = trace(operation.uri);
    let doc = find(target.uri) ?? null;
    if (target.created && !doc) {
      // Text for a file this edit makes from nothing: there is nothing to open until it exists,
      // so it is applied where the file will be once the operations before it have run (below).
      const path = lspPath(operation.uri);
      if (!path) return refuse(`${operation.uri} is not a file.`, index);
      steps.push({ kind: "fresh", path, edits: operation.edits });
      continue;
    }
    if (!doc) {
      // A file renamed by an earlier operation of this edit is opened where it still is: the
      // rename takes the document with it, so the edit lands in it under its new name.
      const path = lspPath(target.uri);
      if (!path) return refuse(`${operation.uri} is not open, and is not a file.`, index);
      try {
        doc = await host.open(path);
        opened.push(doc);
      } catch (error) {
        return refuse(
          `Cannot open ${path}: ${error instanceof Error ? error.message : String(error)}`,
          index,
        );
      }
    }
    if (!host.canEdit(doc)) return refuse(`${doc.name} is read-only.`, index);
    if (doc.source.kind === "proposed")
      return refuse(`${doc.name} is a proposal, not an editable file.`, index);
    if (operation.version !== null && operation.version !== doc.version)
      return refuse(
        `${doc.name} changed since the edit was made (version ${operation.version}, now ${doc.version}).`,
        index,
      );
    const plan = planned.get(doc);
    try {
      // Several operations for one document apply in turn, each to the result of the last.
      planned.set(doc, {
        version: plan?.version ?? doc.version,
        text: applyTextEdits(plan?.text ?? doc.text, operation.edits, encoding),
        // Offsets into the document's text as it is now, so only the first operation's are
        // usable; see the field's own comment.
        ranges: plan ? null : rangesOf(doc.text, operation.edits, encoding),
      });
    } catch (error) {
      if (error instanceof OverlappingEditsError)
        return refuse(`The edits to ${doc.name} overlap.`, index);
      throw error;
    }
    // Applied where the server first mentioned the document, once, as the whole of its new text.
    if (!plan) steps.push({ kind: "document", doc });
  }

  // --- Apply -------------------------------------------------------------------------------
  // Opening the files took awaits, and each document's new text was computed before them. It
  // replaces the whole text, so anything typed in one of them since would be overwritten: the
  // edit is refused instead, having changed nothing.
  for (const [doc, plan] of planned)
    if (doc.version !== plan.version)
      return refuse(`${doc.name} changed while the edit was being prepared; nothing was applied.`);

  const changed: string[] = [];
  const touched: TextDocument[] = [];
  const editText = (doc: TextDocument, text: string) => {
    if (text === doc.text) return;
    host.documents.edit(doc.key, text);
    changed.push(doc.key);
    touched.push(doc);
  };
  /**
   * The planned change, as ranges where they are known and as the whole text otherwise
   * (ED-15.1). Either way one version and one event, so a server watching versions sees the
   * same thing and only the editor notices the difference.
   */
  const editPlanned = (doc: TextDocument, plan: { text: string; ranges: TextRange[] | null }) => {
    if (plan.text === doc.text) return;
    if (plan.ranges) host.documents.editRanges(doc.key, plan.ranges);
    else host.documents.edit(doc.key, plan.text);
    changed.push(doc.key);
    touched.push(doc);
  };
  try {
    for (const step of steps) {
      if (step.kind === "operation") {
        const operation = step.operation;
        if (operation.kind === "create") {
          await host.createFile(lspPath(operation.uri)!, operation.options);
        } else if (operation.kind === "rename") {
          await host.renameFile(
            lspPath(operation.oldUri)!,
            lspPath(operation.newUri)!,
            operation.options,
          );
        } else {
          await host.deleteFile(lspPath(operation.uri)!, operation.options);
        }
      } else if (step.kind === "fresh") {
        // Created by this edit a moment ago: opened and given its text now.
        const fresh = await host.open(step.path);
        editText(fresh, applyTextEdits(fresh.text, step.edits, encoding));
      } else {
        const plan = planned.get(step.doc)!;
        // A file operation before this one had to be awaited, and the document may have been
        // typed in while it ran: stopping says what was done rather than losing the typing.
        if (step.doc.version !== plan.version)
          throw new Error(`${step.doc.name} changed while the edit was being applied`);
        editPlanned(step.doc, plan);
      }
    }
  } catch (error) {
    host.reveal?.(touched);
    return {
      applied: false,
      failureReason: `Stopped part-way${changed.length ? ` (${changed.length} file(s) already edited)` : ""}: ${
        error instanceof Error ? error.message : String(error)
      }`,
      changed,
    };
  }
  // Opened for the edit but left unchanged: closed again.
  for (const doc of opened)
    if (!changed.includes(doc.key) && host.documents.get(doc.key) && !doc.dirty)
      host.documents.close(doc.key);
  host.reveal?.(touched);
  return { applied: true, changed };
}
