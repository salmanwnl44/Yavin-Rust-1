import { native, onCloneProgress } from "../native";
import { currentGit } from "../workspaces";
import type { DialogRequest } from "../../components/ui/AppDialog";

/**
 * The folder `git clone` itself would create for a URL: the last segment, without `.git`.
 * Offered as the default so the common case is a paste and two clicks.
 */
export function suggestedCloneFolder(url: string): string {
  return (
    url
      .trim()
      .replace(/\/+$/, "")
      .replace(/\.git$/, "")
      .split(/[/:]/)
      .pop() || "repository"
  );
}

/**
 * A clone's progress in one line: "Receiving objects 42% (1234/5678)" (GIT-03).
 *
 * Git's phase names are already the plainest description of what is happening, so they are
 * shown as they come rather than translated into something of Yavin's own.
 */
export function describeCloneStep(step: {
  phase: string;
  percent: number | null;
  counted: string | null;
}): string {
  const measure = [
    step.percent === null ? "" : `${step.percent}%`,
    step.counted === null ? "" : `(${step.counted})`,
  ]
    .filter(Boolean)
    .join(" ");
  return measure ? `${step.phase} ${measure}` : step.phase;
}

/**
 * "Clone…": ask for the URL, pick the folder to clone into, then open the result like any
 * other repository.
 *
 * It lives here rather than in Source Control because the welcome page offers it too -- it
 * is one of the three things there is to do in a window with no folder open, and it would be
 * odd to have to find the Source Control view first.
 */
export function cloneRepository(
  onDialog: (request: DialogRequest) => void,
  /** Told where the clone landed, for callers that want to open it as the workspace. */
  onCloned?: (root: string) => void,
): void {
  onDialog({
    title: "Clone repository",
    message: "The repository URL to clone from.",
    input: "",
    confirmLabel: "Choose Folder…",
    submit: async (url) => {
      const trimmed = url.trim();
      if (!trimmed) throw new Error("Enter a repository URL.");
      const parent = await native("pick_folder_dialog").catch(() => null);
      if (!parent) return;
      // The clone's own id: what its progress events carry, and what cancelling it names,
      // since there is no repository to name until it has finished (GIT-03).
      const cloneId = crypto.randomUUID();
      onDialog({
        title: "Folder name",
        message: `Cloning into a new folder inside ${parent}.`,
        input: suggestedCloneFolder(trimmed),
        confirmLabel: "Clone",
        progress: {
          watch: (report) => {
            report("Starting…");
            return onCloneProgress((step) => {
              if (step.cloneId !== cloneId) return;
              report(describeCloneStep(step));
            });
          },
          // Cancel while it runs stops Git, and the clone removes the folder it had begun
          // filling; the dialog stays to report what came of it.
          stop: () => void native("git_cancel_repo", { repoId: cloneId }).catch(() => undefined),
        },
        submit: async (folder) => {
          const name = folder.trim();
          if (!name) throw new Error("Enter a folder name.");
          // Reported by the dialog itself (it renders a thrown error), so a failed clone
          // explains itself instead of closing as though it had worked.
          const info = await native("git_clone_repo", {
            parent,
            url: trimmed,
            folder: name,
            cloneId,
          });
          await currentGit().open(info.root, { makeActive: true });
          onCloned?.(info.root);
        },
      });
    },
  });
}
