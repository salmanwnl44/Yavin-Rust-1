import { useRef, type KeyboardEvent } from "react";

export function ActivityBar({
  activeTab,
  gitBadge = "",
  extensionsBadge = "",
  onSelectTab,
  onOpenSettings,
  onOpenAccounts = onOpenSettings,
  extensionTabs = [],
  showLocalHistory = false,
}: {
  activeTab: string;
  /** Extensions' own Activity Bar containers (IDE-08): `ext:<containerId>` tabs, a generic icon. */
  extensionTabs?: readonly { id: string; title: string }[];
  gitBadge?: string;
  /** Extension updates available (IDE-09); recommendations never badge. */
  extensionsBadge?: string;
  onSelectTab: (tab: string) => void;
  /** The gear: the Settings view (Ctrl+,). */
  onOpenSettings: () => void;
  /** Local History is unfinished (nothing records history yet): shown only when asked for. */
  showLocalHistory?: boolean;
  /** The account button; there are no accounts yet. */
  onOpenAccounts?: () => void;
}) {
  const topTabs = [
    {
      id: "explorer",
      name: "Explorer",
      title: "Explorer (Ctrl+Shift+E)",
      icon: (
        <svg
          width="20"
          height="20"
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.75"
          strokeLinecap="round"
          strokeLinejoin="round"
        >
          <path d="M22 19a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h5l2 3h9a2 2 0 0 1 2 2z" />
        </svg>
      ),
    },
    {
      id: "search",
      name: "Search",
      title: "Search (Ctrl+Shift+F)",
      icon: (
        <svg
          width="20"
          height="20"
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.75"
          strokeLinecap="round"
          strokeLinejoin="round"
        >
          <circle cx="11" cy="11" r="8" />
          <path d="m21 21-4.3-4.3" />
        </svg>
      ),
    },
    {
      id: "git",
      name: "Source Control",
      title: "Source Control (Ctrl+Shift+G)",
      badge: gitBadge,
      icon: (
        <svg
          width="20"
          height="20"
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.75"
          strokeLinecap="round"
          strokeLinejoin="round"
        >
          <circle cx="18" cy="18" r="3" />
          <circle cx="6" cy="6" r="3" />
          <path d="M6 21V9a9 9 0 0 0 9 9" />
        </svg>
      ),
    },
    {
      id: "history",
      name: "Local History",
      title: "Local History",
      icon: (
        <svg
          width="20"
          height="20"
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.75"
          strokeLinecap="round"
          strokeLinejoin="round"
        >
          <path d="M3 12a9 9 0 1 0 3-6.7L3 8" />
          <path d="M3 3v5h5" />
          <path d="M12 7v5l3 2" />
        </svg>
      ),
    },
    {
      id: "run",
      name: "Run",
      title: "Run",
      icon: (
        <svg
          width="20"
          height="20"
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.75"
          strokeLinecap="round"
          strokeLinejoin="round"
        >
          <polygon points="6 3 20 12 6 21 6 3" />
        </svg>
      ),
    },
    {
      id: "debug",
      name: "Run and Debug",
      title: "Run and Debug",
      icon: (
        <svg
          width="20"
          height="20"
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.75"
          strokeLinecap="round"
          strokeLinejoin="round"
        >
          <rect x="8" y="6" width="8" height="14" rx="4" />
          <path d="M12 20v-9M8 11H4M20 11h-4M8 16H5M19 16h-3M9 7 7 4M15 7l2-3" />
        </svg>
      ),
    },
    {
      id: "extensions",
      name: "Extensions & Plugins",
      title: "Extensions & Plugins (Ctrl+Shift+X)",
      badge: extensionsBadge,
      icon: (
        <svg
          width="20"
          height="20"
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.75"
          strokeLinecap="round"
          strokeLinejoin="round"
        >
          <rect x="3" y="3" width="8" height="8" rx="1.5" />
          <rect x="13" y="3" width="8" height="8" rx="1.5" />
          <rect x="3" y="13" width="8" height="8" rx="1.5" />
          <rect x="13" y="13" width="8" height="8" rx="1.5" />
        </svg>
      ),
    },
  ];

  const tabs = [
    ...topTabs.filter((tab) => showLocalHistory || tab.id !== "history"),
    ...extensionTabs.map((tab) => ({
      id: tab.id,
      name: tab.title,
      title: tab.title,
      badge: undefined as string | undefined,
      icon: (
        <svg
          width="20"
          height="20"
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="1.75"
          strokeLinecap="round"
          strokeLinejoin="round"
          aria-hidden="true"
        >
          <path d="M10 3h4v3a2 2 0 1 0 4 0V3h3v7h-3a2 2 0 1 0 0 4h3v7h-7v-3a2 2 0 1 0-4 0v3H3v-7h3a2 2 0 1 0 0-4H3V3h7z" />
        </svg>
      ),
    })),
  ];
  // The active container is the one in the tab order; when none is (an extension container that
  // is gone, say), the first keeps the rail reachable by Tab. Arrow keys then rove among the rest.
  const anyActive = tabs.some((tab) => tab.id === activeTab);
  const tablistRef = useRef<HTMLDivElement>(null);
  const onTablistKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    const buttons = Array.from(
      tablistRef.current?.querySelectorAll<HTMLButtonElement>('[role="tab"]') ?? [],
    );
    if (buttons.length === 0) return;
    const current = buttons.indexOf(document.activeElement as HTMLButtonElement);
    let next = current;
    if (event.key === "ArrowDown") next = current < 0 ? 0 : (current + 1) % buttons.length;
    else if (event.key === "ArrowUp")
      next = current < 0 ? buttons.length - 1 : (current - 1 + buttons.length) % buttons.length;
    else if (event.key === "Home") next = 0;
    else if (event.key === "End") next = buttons.length - 1;
    else return;
    event.preventDefault();
    buttons[next]?.focus();
  };

  return (
    <aside
      aria-label="Activity Bar"
      className="flex w-12 flex-col items-center border-r border-[#151515] bg-[#000000] py-3 select-none shrink-0 z-10"
    >
      {/* Top Nav Buttons — a vertical tablist: one container per view, arrow keys rove. */}
      <div
        ref={tablistRef}
        role="tablist"
        aria-label="Views"
        aria-orientation="vertical"
        onKeyDown={onTablistKeyDown}
        className="flex flex-col items-center gap-1.5 w-full"
      >
        {tabs.map((tab, index) => {
          const isActive = activeTab === tab.id;
          const tabbable = isActive || (!anyActive && index === 0);
          return (
            <button
              key={tab.id}
              role="tab"
              aria-selected={isActive}
              aria-label={tab.badge ? `${tab.name}, ${tab.badge}` : tab.name}
              tabIndex={tabbable ? 0 : -1}
              onClick={() => onSelectTab(tab.id)}
              title={tab.title}
              className={`group relative flex size-10 items-center justify-center rounded-lg transition-all focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-focus ${
                isActive
                  ? "text-white bg-[#0e0e0e]"
                  : "text-ink-3 hover:text-ink-2 hover:bg-[#080808]"
              }`}
            >
              {/* Active Pill Marker on Left */}
              {isActive && (
                <span className="absolute left-0 top-1/2 -translate-y-1/2 h-5 w-[2.5px] rounded-r bg-indigo-500 shadow-[0_0_8px_rgba(99,102,241,0.8)]" />
              )}
              {tab.icon}

              {/* Notification Badge (announced via the button's aria-label, so hidden here). */}
              {tab.badge && (
                <span
                  aria-hidden="true"
                  className="absolute top-1 right-1 flex size-3.5 items-center justify-center rounded-full bg-indigo-600 text-[8.5px] font-bold text-white shadow-sm"
                >
                  {tab.badge}
                </span>
              )}
            </button>
          );
        })}
      </div>

      {/* Bottom Profile & Settings */}
      <div className="mt-auto flex flex-col items-center gap-1.5 w-full">
        <button
          onClick={onOpenAccounts}
          title="Accounts"
          aria-label="Accounts"
          className="group relative flex size-10 items-center justify-center rounded-lg text-ink-3 hover:text-ink-2 hover:bg-[#080808] transition-all focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-focus"
        >
          <div
            aria-hidden="true"
            className="size-5 rounded-full bg-gradient-to-tr from-zinc-700 to-zinc-500 flex items-center justify-center text-[10px] font-bold text-white"
          >
            S
          </div>
        </button>
        <button
          onClick={onOpenSettings}
          title="Settings (Ctrl+,)"
          aria-label="Settings"
          className="group relative flex size-10 items-center justify-center rounded-lg text-ink-3 hover:text-white hover:bg-[#080808] transition-all focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-focus"
        >
          <svg
            aria-hidden="true"
            width="20"
            height="20"
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            strokeWidth="1.75"
            strokeLinecap="round"
            strokeLinejoin="round"
          >
            <path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z" />
            <circle cx="12" cy="12" r="3" />
          </svg>
        </button>
      </div>
    </aside>
  );
}
