/**
 * What to ask before unsaved work would be thrown away (ED-1).
 *
 * Closing an editor, closing the window and opening another folder each asked one question
 * with one answer: discard, or stay. The one thing the user most likely wanted -- to save --
 * was not on offer, so the only way to keep the work was to cancel, save by hand, and do it
 * again. Every one of those paths now offers Save, Don't Save and Cancel.
 */

/** What the user chose. `cancel` is also what dismissing the question means. */
export type UnsavedAction = "save" | "discard" | "cancel";

/** What is about to happen to the unsaved work. */
export type UnsavedContext = "close-editors" | "close-window" | "switch-workspace";

export interface UnsavedQuestion {
  readonly title: string;
  readonly message: string;
  readonly options: readonly { value: string; label: string; description: string }[];
}

const SAVE = "save";
const DISCARD = "discard";

/** The files, as the user knows them: a few by name, more by number. */
function subject(names: readonly string[]): string {
  if (names.length === 1) return names[0];
  if (names.length === 2) return `${names[0]} and ${names[1]}`;
  if (names.length === 3) return `${names[0]}, ${names[1]} and ${names[2]}`;
  return `${names.length} files`;
}

const whatFollows = (context: UnsavedContext): string =>
  context === "close-window"
    ? "closing Yavin"
    : context === "switch-workspace"
      ? "opening another folder"
      : "closing";

/**
 * The question to ask about `names`, which are the unsaved documents in the order the user
 * sees them. Never ask it with none: there is nothing to lose then.
 */
export function unsavedQuestion(
  context: UnsavedContext,
  names: readonly string[],
): UnsavedQuestion {
  const one = names.length === 1;
  const following = whatFollows(context);
  return {
    title: one ? `Save ${names[0]}?` : `Save ${subject(names)}?`,
    message: `${one ? "It has" : "They have"} changes that are not saved. ${
      one ? "It is" : "They are"
    } lost by ${following} without saving.`,
    options: [
      {
        value: SAVE,
        label: names.length > 1 ? "Save All" : "Save",
        description: one
          ? "Save it, then go on."
          : "Save every one of them, then go on. One that cannot be saved stops nothing else.",
      },
      {
        value: DISCARD,
        label: "Don't Save",
        description: one
          ? "Throw the changes away and go on."
          : "Throw all of the changes away and go on.",
      },
    ],
  };
}

/** The chosen option, as an action. Anything unrecognised is read as the safe answer. */
export function unsavedAction(value: string): UnsavedAction {
  return value === SAVE ? "save" : value === DISCARD ? "discard" : "cancel";
}
