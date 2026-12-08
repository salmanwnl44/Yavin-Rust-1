/**
 * Features that are in the build but not finished, each behind a setting that is off by default.
 *
 * A feature belongs here when showing it would promise something the product cannot do yet:
 * - Local History: the panel reads the workspace's history, but nothing in the app records any,
 *   so it would say "No Local History yet" forever.
 * - AI Assistant: the panel has no provider behind it; a message typed into it is not processed.
 *
 * Turning a setting on shows the feature as it is, for development and testing.
 */
import { booleanSetting, type SettingScope } from "./settings/settings.ts";

const SECTION = "Preview features";
const USER_ONLY: readonly SettingScope[] = ["user"];

export const PREVIEW_LOCAL_HISTORY = booleanSetting({
  id: "preview.localHistory",
  title: "Local History (unfinished)",
  description:
    "Show the Local History view. It is read-only and nothing records history yet, so it stays empty.",
  section: SECTION,
  default: false,
  scopes: USER_ONLY,
});

export const PREVIEW_AI_ASSISTANT = booleanSetting({
  id: "preview.aiAssistant",
  title: "AI Assistant panel (unfinished)",
  description:
    "Show the AI Assistant panel. No AI provider is connected: messages typed into it are not processed.",
  section: SECTION,
  default: false,
  scopes: USER_ONLY,
});

export const PREVIEW_SETTING_LIST = [PREVIEW_LOCAL_HISTORY, PREVIEW_AI_ASSISTANT] as const;
