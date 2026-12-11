import type { FileNode } from "../../types";
import type { MenuItem } from "../ui/ContextMenu";
import { FileIcon, FolderClosedIcon, FolderOpenIcon } from "../ui/FileIcons";
import {
  CollapseIcon,
  CopyIcon,
  CutIcon,
  FilePlusIcon,
  FolderPlusIcon,
  LinkIcon,
  PasteIcon,
  PencilIcon,
  PlusIcon,
  RefreshIcon,
  RelativePathIcon,
  TerminalIcon,
  TrashIcon,
} from "../ui/Icons";
import { cleanPath, containingDir, getRelativePath } from "./paths";
import type { ExplorerAction } from "./actions";
import { languageFor } from "../../services/language";

/** A menu entry, present only if the provider supports what it does (`undefined` drops it). */
type Maybe = MenuItem | undefined;

export type Clipboard = { nodes: FileNode[]; op: "copy" | "cut" } | null;

/** Everything the explorer menus can do; supplied by the Sidebar. */
export interface MenuActions {
  newFile(parentPath: string): void;
  newFolder(parentPath: string): void;
  paste(targetDir: string): void;
  cut(node: FileNode): void;
  copy(node: FileNode): void;
  copyPath(node: FileNode, relative: boolean): void;
  rename(node: FileNode): void;
  duplicate(node: FileNode): void;
  remove(node: FileNode): void;
  /** Deletes for good, bypassing the Recycle Bin (ED-4.1). */
  removePermanently(node: FileNode): void;
  reveal(path: string): void;
  openFile(node: FileNode): void;
  openFolderDialog(): void;
  refresh(): void;
  collapseAll(): void;
  /**
   * "Open in Integrated Terminal" on a resource: the window works out the folder (a file's is
   * the one holding it) through the resource rules, never the explorer.
   */
  openTerminal(target: { path: string; isDir: boolean }): void;
}

const divider: MenuItem = { divider: true };

/** "File" / "Folder" for a single target, "3 Items" when a selection is being acted on. */
function subject(node: FileNode, count: number) {
  return count > 1 ? `${count} Items` : node.is_dir ? "Folder" : "File";
}

/** Cut / Copy / Paste — identical for files and folders, only the paste target differs. */
function clipboardItems(
  node: FileNode,
  clipboard: Clipboard,
  actions: MenuActions,
  can: (action: ExplorerAction) => boolean,
): Maybe[] {
  return [
    can("cut")
      ? {
          icon: <CutIcon className="text-zinc-400" />,
          label: "Cut",
          shortcut: "Ctrl+X",
          onClick: () => actions.cut(node),
        }
      : undefined,
    can("copy")
      ? {
          icon: <CopyIcon className="text-zinc-400" />,
          label: "Copy",
          shortcut: "Ctrl+C",
          onClick: () => actions.copy(node),
        }
      : undefined,
    can("paste") ? pasteItem(containingDir(node.path, node.is_dir), clipboard, actions) : undefined,
  ];
}

function pasteItem(targetDir: string, clipboard: Clipboard, actions: MenuActions): MenuItem {
  const held = clipboard
    ? clipboard.nodes.length === 1
      ? clipboard.nodes[0].name
      : `${clipboard.nodes.length} items`
    : "";
  return {
    icon: <PasteIcon className={clipboard ? "text-emerald-400" : "text-zinc-500"} />,
    label: clipboard ? `Paste (${held})` : "Paste",
    shortcut: "Ctrl+V",
    disabled: !clipboard,
    onClick: () => actions.paste(targetDir),
  };
}

/** Copy Path / Copy Relative Path / Reveal — identical for files and folders. */
function pathItems(node: FileNode, actions: MenuActions): MenuItem[] {
  return [
    {
      icon: <LinkIcon className="text-zinc-400" />,
      label: "Copy Path",
      shortcut: "Shift+Alt+C",
      onClick: () => actions.copyPath(node, false),
    },
    {
      icon: <RelativePathIcon className="text-zinc-400" />,
      label: "Copy Relative Path",
      onClick: () => actions.copyPath(node, true),
    },
    {
      icon: <FolderOpenIcon name={node.name} className="size-4" />,
      label: "Reveal in File Explorer",
      onClick: () => actions.reveal(node.path),
    },
    {
      icon: <TerminalIcon className="text-zinc-400" />,
      label: "Open in Integrated Terminal",
      // A file opens a terminal in the folder holding it, which is what VS Code does and
      // what anyone asking for a terminal "here" means. The window works that folder out.
      onClick: () => actions.openTerminal({ path: node.path, isDir: node.is_dir }),
    },
  ];
}

/** Rename / Duplicate / Delete — the wording follows how many entries are targeted. */
function editItems(
  node: FileNode,
  count: number,
  actions: MenuActions,
  can: (action: ExplorerAction) => boolean,
): Maybe[] {
  return [
    can("rename")
      ? {
          icon: <PencilIcon className="text-amber-400" />,
          label: "Rename...",
          shortcut: "F2",
          disabled: count > 1,
          reason: count > 1 ? "Rename works on one entry at a time." : undefined,
          onClick: () => actions.rename(node),
        }
      : undefined,
    can("duplicate")
      ? {
          icon: <CopyIcon className="text-zinc-400" />,
          label: `Duplicate ${subject(node, count)}`,
          shortcut: count > 1 ? undefined : node.is_dir ? undefined : "Ctrl+D",
          onClick: () => actions.duplicate(node),
        }
      : undefined,
    divider,
    can("delete")
      ? {
          icon: <TrashIcon className="text-red-400" />,
          label: `Delete ${subject(node, count)}...`,
          danger: true,
          shortcut: "Delete",
          onClick: () => actions.remove(node),
        }
      : undefined,
    // ED-4.1: the delete above can be taken back out of the Recycle Bin. This one cannot,
    // so it is its own entry rather than something the first does when a key is held.
    can("delete")
      ? {
          icon: <TrashIcon className="text-red-500" />,
          label: `Delete ${subject(node, count)} Permanently...`,
          danger: true,
          shortcut: "Shift+Delete",
          onClick: () => actions.removePermanently(node),
        }
      : undefined,
  ];
}

/**
 * The entries that survive, without dividers that would now start or end the menu or sit
 * next to each other -- what is left when a provider does not support a section's actions.
 */
function tidy(items: Maybe[]): MenuItem[] {
  const kept = items.filter((item): item is MenuItem => item !== undefined);
  const out: MenuItem[] = [];
  for (const item of kept) {
    const isDivider = "divider" in item && item.divider;
    const last = out[out.length - 1];
    if (isDivider && (!last || ("divider" in last && last.divider))) continue;
    out.push(item);
  }
  while (out.length) {
    const last = out[out.length - 1];
    if (!("divider" in last && last.divider)) break;
    out.pop();
  }
  return out;
}

/**
 * Builds the right-click menu for a root (a root row, or the background of the tree), a
 * folder, or a file. Every entry is offered only if `can` says the provider supports it for
 * what the menu is about -- the targets, or the folder things would be created in.
 */
function explorerMenu({
  node,
  isRoot,
  workspacePath,
  clipboard,
  count,
  can,
  actions,
}: {
  node: FileNode | null;
  isRoot: boolean;
  /** The root the menu is for: where New File and Paste put things. */
  workspacePath: string;
  clipboard: Clipboard;
  /** How many entries the destructive items will act on (1 unless a selection is targeted). */
  count: number;
  can: (action: ExplorerAction) => boolean;
  actions: MenuActions;
}): MenuItem[] {
  if (isRoot || !node) {
    return tidy([
      can("newFile")
        ? {
            icon: <PlusIcon className="text-indigo-400" />,
            label: "New File",
            shortcut: "Ctrl+N",
            onClick: () => actions.newFile(workspacePath),
          }
        : undefined,
      can("newFolder")
        ? {
            icon: <FolderClosedIcon className="size-4" />,
            label: "New Folder",
            onClick: () => actions.newFolder(workspacePath),
          }
        : undefined,
      divider,
      can("paste") ? pasteItem(workspacePath, clipboard, actions) : undefined,
      divider,
      {
        icon: <FolderPlusIcon className="text-blue-400" />,
        label: "Open Folder...",
        shortcut: "Ctrl+Shift+O",
        onClick: actions.openFolderDialog,
      },
      {
        icon: <TerminalIcon className="text-zinc-400" />,
        label: "Open in Integrated Terminal",
        onClick: () => actions.openTerminal({ path: workspacePath, isDir: true }),
      },
      can("refresh")
        ? {
            icon: <RefreshIcon className="text-zinc-400" />,
            label: "Refresh Explorer",
            onClick: actions.refresh,
          }
        : undefined,
      {
        icon: <CollapseIcon className="text-zinc-400" />,
        label: "Collapse All Folders",
        onClick: actions.collapseAll,
      },
    ]);
  }

  if (node.is_dir) {
    return tidy([
      can("newFile")
        ? {
            icon: <PlusIcon className="text-indigo-400" />,
            label: "New File...",
            shortcut: "Ctrl+N",
            onClick: () => actions.newFile(node.path),
          }
        : undefined,
      can("newFolder")
        ? {
            icon: <FolderClosedIcon name={node.name} className="size-4" />,
            label: "New Folder...",
            onClick: () => actions.newFolder(node.path),
          }
        : undefined,
      divider,
      ...clipboardItems(node, clipboard, actions, can),
      divider,
      ...pathItems(node, actions),
      divider,
      ...editItems(node, count, actions, can),
    ]);
  }

  return tidy([
    can("open")
      ? {
          icon: <FileIcon name={node.name} className="size-4" />,
          label: "Open File",
          onClick: () => actions.openFile(node),
        }
      : undefined,
    can("newFile")
      ? {
          icon: <FilePlusIcon className="text-indigo-400" />,
          label: "New File in Directory",
          onClick: () => actions.newFile(containingDir(node.path, false)),
        }
      : undefined,
    divider,
    ...clipboardItems(node, clipboard, actions, can),
    divider,
    ...pathItems(node, actions),
    divider,
    ...editItems(node, count, actions, can),
  ]);
}

/** Text put on the clipboard by Copy Path / Copy Relative Path, one entry per line. */
export function pathsToCopy(nodes: FileNode[], workspacePath: string, relative: boolean) {
  return nodes
    .map((node) => (relative ? getRelativePath(node.path, workspacePath) : cleanPath(node.path)))
    .join("\n");
}

/** An extension's `explorer/context` item (IDE-08). */
export interface ExtensionMenuItem {
  title: string;
  when: { key: "resourceExtname" | "resourceLangId"; value: string } | null;
  run(target: string): void;
}

/**
 * The Explorer's context menu: Yavin's own items, then extensions' `explorer/context` items for
 * the entries their `when` matches (IDE-08), run through the command registry.
 */
export function buildExplorerMenu(
  options: Parameters<typeof explorerMenu>[0] & { extensionItems?: readonly ExtensionMenuItem[] },
): MenuItem[] {
  const own = explorerMenu(options);
  const target = options.isRoot ? null : options.node;
  const name = target?.name ?? "";
  const extension = (name.match(/\.[^.]+$/)?.[0] ?? "").toLowerCase();
  const items = (options.extensionItems ?? [])
    .filter(
      (item) =>
        !item.when ||
        (!!target &&
          !target.is_dir &&
          (item.when.key === "resourceExtname"
            ? item.when.value.toLowerCase() === extension
            : item.when.value === languageFor(name))),
    )
    .map((item) => ({
      label: item.title,
      onClick: () => item.run(target?.path ?? options.workspacePath),
    }));
  return items.length ? [...own, divider, ...items] : own;
}
