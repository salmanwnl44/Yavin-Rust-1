import { useEffect, useState, useSyncExternalStore } from "react";
import { vscodeCompatibility } from "../../services/extensions/vscodeCompatibility";
import type { DeclarativeContributions } from "../../services/extensions/declarative";
import {
  grammarStatus as windowGrammarStatus,
  type GrammarStatus,
} from "../../services/extensions/grammarStatus";
import type { ExtensionHostManager } from "../../services/extensions/manager";
import type { ExtensionRegistry } from "../../services/extensions/registry";
import type { ExtensionInstaller } from "../../services/extensions/marketplace/installer";
import type { ExtensionMarketplaceService } from "../../services/extensions/marketplace/service";
import {
  MarketplaceError,
  type MarketplaceExtension,
} from "../../services/extensions/marketplace/types";
import { isOriginOf } from "../../services/extensions/marketplace/provenance";
import { compareVersions } from "../../services/extensions/marketplace/versions";
import { EXTENSION_API } from "../../services/extensions/manifest";
import { describeSignature } from "../../services/extensions/signature";
import { describeIntegrity, describeReplaced } from "../../services/extensions/integrity";
import {
  registryRefusal,
  registryTrust,
} from "../../services/extensions/marketplace/registryTrust";
import type { NativeProvenance } from "../../services/native";

/** Where an installed copy came from (EXT-22), as the inventory recorded it. */
export function describeProvenance(provenance: NativeProvenance): string {
  switch (provenance.kind) {
    case "registry":
      return `A registry: ${provenance.location}`;
    case "openvsx":
      return `Open VSX: ${provenance.location}`;
    case "file":
      return "A package file (not from a registry, so not signed)";
    default:
      return "Not known: it has no package on record (found in the extensions folder)";
  }
}
import { openExternalUrl } from "../../services/git/remoteUrl";
import { CardButton, StatusNotices } from "./ExtensionCard";
import { ExtensionIcon } from "./ExtensionIcon";
import { ExtensionMarkdown } from "./ExtensionMarkdown";
import { ExtensionPermissions } from "./ExtensionPermissions";
import { describeAttempts, lifecycleReason } from "../../services/extensions/lifecycle";
import { statusOf, useExtensionsState } from "./model";
import { ExtensionSettings } from "./ExtensionSettings";
import { profileStore, type ProfileStore } from "../../services/extensions/profiles";
import type { SettingsRegistry } from "../../services/settings/settings";
import type { WorkspaceId } from "../../services/terminalProtocol";

/** Asks the Extensions view to show where profiles are managed (EXT-18). */
export const MANAGE_PROFILES_EVENT = "yavin:manage-extension-profiles";

type Tab = "overview" | "features" | "settings" | "requirements" | "changelog" | "information";
const TABS: { id: Tab; label: string }[] = [
  { id: "overview", label: "Overview" },
  { id: "features", label: "Features" },
  // EXT-18: an installed extension's settings, for the active profile or the user.
  { id: "settings", label: "Settings" },
  { id: "requirements", label: "Requirements" },
  { id: "changelog", label: "Changelog" },
  { id: "information", label: "Information" },
];

function Section({ title, children }: { title: string; children: React.ReactNode }) {
  return (
    <section aria-label={title} className="mb-5">
      <h3 className="mb-2 text-[11px] font-semibold tracking-wider text-zinc-500 uppercase">
        {title}
      </h3>
      {children}
    </section>
  );
}

function Row({ label, children }: { label: string; children: React.ReactNode }) {
  return (
    <div className="flex gap-3 border-b border-[#141414] py-1.5 text-[12.5px]">
      <span className="w-40 shrink-0 text-zinc-500">{label}</span>
      <span className="min-w-0 flex-1 break-words text-zinc-200">{children}</span>
    </div>
  );
}

/**
 * An extension's page (IDE-09), in the editor area: what it is, what it contributes, what it
 * needs, its changelog and versions, and Install / Update / Enable / Disable / Uninstall -- and,
 * installed, its permissions (EXT-07). It shows only what the marketplace published, the
 * installed manifest says and the native inventory allows.
 */
export function ExtensionDetails({
  id,
  registry,
  manager,
  marketplace,
  installer,
  trusted,
  onClose,
  onUninstall,
  declarative,
  settingsRegistry,
  workspace = null,
  profiles = profileStore,
  grammarStatus = windowGrammarStatus,
}: {
  id: string;
  registry: ExtensionRegistry;
  manager: ExtensionHostManager;
  marketplace: ExtensionMarketplaceService;
  installer: ExtensionInstaller;
  trusted: boolean;
  onClose: () => void;
  onUninstall: (id: string) => void;
  /** Extensions' themes and snippets as applied (EXT-04): what could not be. */
  declarative?: DeclarativeContributions;
  /** The settings registry (IDE-03): the user and workspace levels (EXT-18). */
  settingsRegistry?: SettingsRegistry;
  /** The open workspace, whose values win. */
  workspace?: WorkspaceId | null;
  /** The extension profiles (EXT-13): the profile level. */
  profiles?: ProfileStore;
  /** Which of its grammars have stopped colouring documents (FEXT-5.2), and the retry. */
  grammarStatus?: GrammarStatus;
}) {
  const state = useExtensionsState({ registry, manager, marketplace, installer });
  const applied = useSyncExternalStore(
    (listener) => declarative?.subscribe(listener) ?? (() => undefined),
    () => declarative?.getSnapshot() ?? null,
    () => declarative?.getSnapshot() ?? null,
  );
  const struckOut = useSyncExternalStore(
    grammarStatus.subscribe,
    grammarStatus.getSnapshot,
    grammarStatus.getSnapshot,
  ).filter((one) => one.extensionId === id);
  const entry = state.registry.extensions.find((one) => one.id === id);
  const [listing, setListing] = useState<{
    status: "loading" | "loaded" | "error";
    extension?: MarketplaceExtension;
    error?: string;
  }>({ status: "loading" });
  const [tab, setTab] = useState<Tab>("overview");
  const [documents, setDocuments] = useState<
    Partial<Record<"readme" | "changelog", string | null | Error>>
  >({});
  const [attempt, setAttempt] = useState(0);

  useEffect(() => {
    const controller = new AbortController();
    setListing({ status: "loading" });
    setDocuments({});
    marketplace.getExtension(id, controller.signal).then(
      (extension) => setListing({ status: "loaded", extension }),
      (error: unknown) => {
        if (controller.signal.aborted) return;
        setListing({
          status: "error",
          error:
            error instanceof MarketplaceError && error.code === "NotFound"
              ? "This extension is not in the marketplace."
              : ((error as Error).message ?? String(error)),
        });
      },
    );
    return () => controller.abort();
  }, [id, marketplace, state.market.providerId, attempt]);

  const wantsDocument = tab === "overview" ? "readme" : tab === "changelog" ? "changelog" : null;
  useEffect(() => {
    if (!wantsDocument || listing.status !== "loaded" || wantsDocument in documents) return;
    let live = true;
    marketplace.getDocument(id, wantsDocument).then(
      (text) => live && setDocuments((d) => ({ ...d, [wantsDocument]: text })),
      (error: Error) => live && setDocuments((d) => ({ ...d, [wantsDocument]: error })),
    );
    return () => {
      live = false;
    };
  }, [wantsDocument, listing.status, id, marketplace, documents]);

  const extension = listing.extension;
  const manifest = entry?.manifest;
  const signature = describeSignature(entry?.signature, entry?.integrity);
  const integrity = describeIntegrity(entry?.integrity);
  const name = manifest?.displayName ?? extension?.displayName ?? id;
  // EXT-22: an update or install the shown registry refuses is not offered.
  useSyncExternalStore(registryTrust.subscribe, registryTrust.getSnapshot);
  const trustNow = state.market.providerId !== "openvsx" ? registryTrust.latest() : null;
  const status = statusOf(id, state, trusted, marketplace, extension, trustNow);
  const operation = state.operations.operations[id];
  const failure = state.operations.failures[id];
  const update = state.market.updates[id];
  const latest = extension ? marketplace.latestCompatible(extension) : null;
  const compatibility = extension ? marketplace.compatibility(extension, latest?.version) : null;
  const runtime = state.runtime.statuses[id];
  // EXT-25: a VS Code extension's verdict, from its report and what its code did here.
  const unsupportedApis = state.runtime.unsupported?.[id] ?? [];
  const vscode = manifest?.vsix
    ? vscodeCompatibility(
        manifest.vsix,
        runtime ?? null,
        unsupportedApis,
        applied?.problems[id] ?? [],
      )
    : null;
  const report = (promise: Promise<unknown>) => void promise.catch(() => undefined);

  const commands = manifest
    ? manifest.contributes.commands.map((c) => ({
        command: c.command,
        title: c.category ? `${c.category}: ${c.title}` : c.title,
      }))
    : (extension?.contributes?.commands ?? []);
  const settings = manifest
    ? manifest.contributes.settings.map((s) => ({ id: s.id, description: s.description }))
    : (extension?.contributes?.settings ?? []);

  if (!entry && listing.status === "error")
    return (
      <div
        role="region"
        aria-label={`Extension: ${id}`}
        className="flex flex-1 flex-col items-center justify-center gap-3 bg-black text-[13px] text-zinc-400"
      >
        <p>{listing.error}</p>
        <div className="flex gap-2">
          <CardButton label="Retry" onClick={() => setAttempt((n) => n + 1)}>
            Retry
          </CardButton>
          <CardButton label="Back to Extensions" onClick={onClose}>
            Back
          </CardButton>
        </div>
      </div>
    );

  return (
    <div
      role="region"
      aria-label={`Extension: ${name}`}
      className="flex min-h-0 flex-1 flex-col bg-black text-zinc-300"
    >
      <div className="flex items-center gap-2 border-b border-[#141414] px-4 py-2 text-[12px]">
        <button
          aria-label="Back to Extensions"
          onClick={onClose}
          className="text-zinc-500 hover:text-zinc-200"
        >
          ← Extensions
        </button>
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto">
        <header className="flex gap-5 px-8 pt-6 pb-4">
          <ExtensionIcon id={id} name={name} marketplace={marketplace} size={96} />
          <div className="min-w-0 flex-1">
            <h1 className="truncate text-[22px] font-semibold text-zinc-100">{name}</h1>
            <div className="mt-0.5 flex flex-wrap items-center gap-x-3 gap-y-1 text-[12.5px] text-zinc-400">
              <span>
                {extension?.publisherDisplayName ?? manifest?.publisher ?? extension?.publisher}
              </span>
              <span className="text-zinc-600">{id}</span>
              <span>v{manifest?.version ?? extension?.version}</span>
              {manifest &&
                extension &&
                compareVersions(extension.version, manifest.version) > 0 && (
                  <span className="text-zinc-500">latest v{extension.version}</span>
                )}
            </div>
            <p className="mt-2 text-[13px] text-zinc-300">
              {manifest?.description || extension?.description}
            </p>
            <div className="mt-3 flex flex-wrap items-center gap-2">
              {!entry && (
                <CardButton
                  primary
                  label={`Install ${name}`}
                  disabled={!!operation || !latest || !!registryRefusal(trustNow, false)}
                  title={
                    registryRefusal(trustNow, false) ??
                    (!latest ? compatibility?.reasons[0] : undefined)
                  }
                  onClick={() => report(installer.install(id))}
                >
                  {operation ? "Installing…" : "Install"}
                </CardButton>
              )}
              {entry && update && !registryRefusal(trustNow, !!entry.manifest.main) && (
                <CardButton
                  primary
                  label={`Update ${name}`}
                  disabled={!!operation}
                  onClick={() => report(installer.update(id))}
                >
                  {operation ? "Updating…" : `Update to ${update.available}`}
                </CardButton>
              )}
              {/* FEXT-4.4: an activation that failed can be tried again from its own page, with
                  what Yavin has already tried said beside it. */}
              {entry && state.runtime.statuses[id]?.state === "failed" && !!entry.manifest.main && (
                <CardButton
                  label={`Retry activating ${name}`}
                  disabled={!!operation || !!lifecycleReason(state.runtime.busy)}
                  title={
                    lifecycleReason(state.runtime.busy) ??
                    describeAttempts(state.runtime.statuses[id]) ??
                    undefined
                  }
                  onClick={() => report(manager.retryActivation(id))}
                >
                  Retry activation
                </CardButton>
              )}
              {entry && (
                <CardButton
                  label={entry.enabled ? `Disable ${name}` : `Enable ${name}`}
                  disabled={!!operation}
                  onClick={() => registry.setEnabled(id, !entry.enabled)}
                >
                  {entry.enabled ? "Disable" : "Enable"}
                </CardButton>
              )}
              {entry && installer.removable(entry) && (
                <CardButton
                  label={`Uninstall ${name}`}
                  disabled={!!operation}
                  onClick={() => onUninstall(id)}
                >
                  Uninstall
                </CardButton>
              )}
              <span data-testid="extension-details-state" className="text-[12px] text-zinc-400">
                {status.label}
                {/* Said in full in the integrity note below, with its action: not twice. */}
                {status.detail && !(integrity && !integrity.runs && entry?.manifest.main)
                  ? ` — ${status.detail}`
                  : ""}
              </span>
            </div>
            {/* What the integrity note below says (with its action) is not said twice. */}
            <StatusNotices
              notices={status.notices?.filter(
                (n) => n.kind !== "integrity" && n.kind !== "fallback",
              )}
              className="mt-1 text-[12px]"
            />
            {failure && (
              <div
                role="alert"
                className="mt-2 rounded border border-red-900/60 bg-red-950/30 px-2 py-1 text-[12px] text-red-300"
              >
                {failure.message}
                {failure.detail && (
                  <div className="mt-0.5 text-[11px] text-red-400/70">{failure.detail}</div>
                )}
              </div>
            )}
            {entry && integrity && (integrity.reinstall || entry.replaced || !integrity.runs) && (
              <div
                role="note"
                data-testid="extension-integrity"
                data-state={entry.integrity?.state}
                className={`mt-2 rounded border px-2 py-1.5 text-[12px] ${
                  integrity.runs
                    ? "border-amber-900/60 bg-amber-950/30 text-amber-200/90"
                    : "border-red-900/60 bg-red-950/30 text-red-300"
                }`}
              >
                {(integrity.reinstall || !integrity.runs) && (
                  <p>
                    <span className="font-medium">
                      {integrity.runs
                        ? integrity.label
                        : integrity.reinstall
                          ? "Reinstall Required"
                          : "Not Verified"}
                    </span>{" "}
                    — {integrity.detail}{" "}
                    {/* Every description of a copy that may not run already says so. */}
                    {integrity.runs && (
                      <span data-testid="extension-integrity-runs">Its code may run.</span>
                    )}
                  </p>
                )}
                {entry.replaced && (
                  <p data-testid="extension-replaced" className={integrity.reinstall ? "mt-1" : ""}>
                    <span className="font-medium">Using previous version</span> —{" "}
                    {describeReplaced(entry.replaced, entry.manifest.version)}
                  </p>
                )}
                {(integrity.reinstall || entry.replaced) && (
                  <div className="mt-1.5">
                    <CardButton
                      label={`Reinstall ${name} ${entry.replaced?.version ?? entry.manifest.version}`}
                      disabled={!!operation}
                      onClick={() =>
                        report(
                          installer.install(id, entry.replaced?.version ?? entry.manifest.version),
                        )
                      }
                    >
                      {operation
                        ? "Reinstalling…"
                        : `Reinstall ${entry.replaced?.version ?? entry.manifest.version}`}
                    </CardButton>
                  </div>
                )}
              </div>
            )}
            {!entry && compatibility && !compatibility.compatible && !latest && (
              <p className="mt-2 text-[12px] text-amber-300/90">
                Incompatible: {compatibility.reasons.join(" ")}
              </p>
            )}
          </div>
        </header>

        {manifest?.vsix && (
          <p
            role="note"
            data-testid="vsix-notice"
            className="mx-8 mt-3 rounded border border-amber-900/60 bg-amber-950/30 px-3 py-2 text-[12px] text-amber-200/90"
          >
            {manifest.vsix.runtime
              ? `A VS Code extension (${vscode?.verdict ?? "Not verified"}): its code runs in Yavin's sandbox through the VS Code compatibility layer, with only the permissions you allow; VS Code features Yavin does not provide fail with an error naming them.`
              : `A VS Code extension: Yavin installed only ${manifest.vsix.supported.join(", ")}.${manifest.vsix.code ? " Its code does not run in Yavin, so its commands and other features are not available." : ""}`}{" "}
            Details are under Requirements.
          </p>
        )}

        {entry && (
          <ExtensionPermissions
            entry={entry}
            registry={registry}
            denied={state.runtime.denied[id] ?? null}
          />
        )}

        <nav
          role="tablist"
          aria-label="Extension details"
          className="flex gap-4 border-b border-[#141414] px-8"
        >
          {TABS.filter((one) => one.id !== "settings" || (entry && settingsRegistry)).map((one) => (
            <button
              key={one.id}
              role="tab"
              aria-selected={tab === one.id}
              onClick={() => setTab(one.id)}
              className={`-mb-px border-b-2 py-2 text-[12.5px] ${tab === one.id ? "border-indigo-500 text-zinc-100" : "border-transparent text-zinc-500 hover:text-zinc-300"}`}
            >
              {one.label}
            </button>
          ))}
        </nav>

        <div
          role="tabpanel"
          aria-label={TABS.find((t) => t.id === tab)!.label}
          className="max-w-[900px] px-8 py-5"
        >
          {tab === "overview" &&
            (listing.status === "loading" ? (
              <p className="text-zinc-500">Loading…</p>
            ) : !extension?.hasReadme ? (
              <p className="text-zinc-500">
                {manifest?.description || extension?.description || "No description."}
              </p>
            ) : documents.readme instanceof Error ? (
              <p className="text-red-400/90">
                The description could not be loaded: {documents.readme.message}
              </p>
            ) : documents.readme === undefined ? (
              <p className="text-zinc-500">Loading…</p>
            ) : (
              <ExtensionMarkdown text={documents.readme ?? ""} label="Overview" />
            ))}

          {tab === "features" && (
            <>
              <Section title="Commands">
                {commands.length ? (
                  commands.map((c) => (
                    <Row key={c.command} label={c.title}>
                      <code className="text-[11.5px] text-zinc-500">{c.command}</code>
                    </Row>
                  ))
                ) : (
                  <p className="text-[12.5px] text-zinc-500">None.</p>
                )}
              </Section>
              <Section title="Settings">
                {settings.length ? (
                  settings.map((s) => (
                    <Row key={s.id} label={s.id}>
                      {s.description}
                    </Row>
                  ))
                ) : (
                  <p className="text-[12.5px] text-zinc-500">None.</p>
                )}
              </Section>
              {manifest &&
                (manifest.contributes.views.length > 0 ||
                  manifest.contributes.menus.length > 0) && (
                  <Section title="Views and menus">
                    {manifest.contributes.views.map((v) => (
                      <Row key={v.id} label={v.name}>
                        View ({v.location})
                      </Row>
                    ))}
                    {manifest.contributes.menus.map((m, i) => (
                      <Row key={`${m.location}:${i}`} label={m.location}>
                        {m.command}
                      </Row>
                    ))}
                  </Section>
                )}
            </>
          )}

          {tab === "settings" && entry && settingsRegistry && (
            <ExtensionSettings
              entry={entry}
              registry={registry}
              settings={settingsRegistry}
              workspace={workspace}
              profiles={profiles}
              onSwitched={() => manager.reload()}
              held={lifecycleReason(state.runtime.busy)}
              onManageProfiles={() => window.dispatchEvent(new Event(MANAGE_PROFILES_EVENT))}
            />
          )}

          {tab === "requirements" && (
            <Section title="Requirements">
              <Row label="Yavin extension API">
                {manifest?.engine ??
                  latest?.engines.yavin ??
                  extension?.engines.yavin ??
                  "Not stated"}{" "}
                (this Yavin: {EXTENSION_API})
              </Row>
              <Row label="Kind">
                {manifest?.vsix
                  ? manifest.vsix.runtime
                    ? "A VS Code extension: its code runs in Yavin's extension sandbox through the VS Code compatibility layer (needs a trusted folder)."
                    : "A VS Code extension: its declarative contributions install; its code does not run."
                  : latest?.packageFormat === "vsix"
                    ? "A VS Code extension (not verified until installed)."
                    : (manifest
                          ? manifest.main
                            ? "code"
                            : "declarative"
                          : extension?.extensionKind) === "declarative"
                      ? "Declarative: it only contributes; no code runs."
                      : "Runs code in Yavin's extension host (needs a trusted folder)."}
              </Row>
              {(manifest?.dependencies.length ?? 0) > 0 && (
                <Row label="Depends on">{manifest!.dependencies.join(", ")}</Row>
              )}
              {extension?.versions[0]?.platforms && (
                <Row label="Platforms">{extension.versions[0].platforms.join(", ")}</Row>
              )}
              {compatibility && (
                <Row label="Compatibility">
                  {compatibility.compatible
                    ? ["Compatible", ...(compatibility.notes ?? [])].join(" — ")
                    : `Incompatible — ${compatibility.reasons.join(" ")}`}
                </Row>
              )}
              {integrity && (
                <Row label="Installed files">
                  <span data-testid="extension-files" data-state={entry?.integrity?.state}>
                    <span
                      className={
                        integrity.label === "Verified Files" ? "text-emerald-300" : "text-amber-300"
                      }
                    >
                      {integrity.label}
                    </span>
                    {" — "}
                    {integrity.detail}
                  </span>
                </Row>
              )}
              {entry?.source.kind === "folder" && (
                <Row label="Signature">
                  <span data-testid="extension-signature" data-signed={String(signature.signed)}>
                    <span className={signature.signed ? "text-emerald-300" : "text-amber-300"}>
                      {signature.label}
                    </span>
                    {" — "}
                    {signature.detail}
                  </span>
                </Row>
              )}
              {!trusted && (
                <Row label="This folder">
                  Not trusted: installed extensions' code does not run here.
                </Row>
              )}
            </Section>
          )}
          {tab === "requirements" && manifest?.vsix && vscode && (
            <Section title="VS Code compatibility">
              <div data-testid="vsix-report" data-verdict={vscode.verdict}>
                <Row label="Verdict">
                  <span
                    data-testid="vsix-verdict"
                    className={
                      vscode.verdict === "Compatible"
                        ? "text-emerald-300"
                        : vscode.verdict === "Incompatible"
                          ? "text-red-300"
                          : "text-amber-300"
                    }
                  >
                    {vscode.verdict}
                  </span>
                  {vscode.reasons.length > 0 && <span> — {vscode.reasons.join(" ")}</span>}
                </Row>
                {manifest.vsix.vscode && (
                  <Row label="Made for">
                    VS Code {manifest.vsix.vscode} (shown, not enforced: Yavin provides the APIs
                    listed in its compatibility inventory, not a VS Code version)
                  </Row>
                )}
                <Row label="Installed">{vscode.installed}</Row>
                <Row label="Activation">
                  <span data-testid="vsix-activation">{vscode.activation}</span>
                </Row>
                {unsupportedApis.length > 0 && (
                  <Row label="Used, not provided">
                    <ul className="list-disc pl-4" data-testid="vsix-unsupported">
                      {unsupportedApis.map((line) => (
                        <li key={line}>{line}</li>
                      ))}
                    </ul>
                  </Row>
                )}
                {manifest.vsix.ignored.length > 0 && (
                  <Row label="Not supported">
                    <ul className="list-disc pl-4">
                      {manifest.vsix.ignored.map((line) => (
                        <li key={line}>{line}</li>
                      ))}
                    </ul>
                  </Row>
                )}
                {manifest.vsix.rejected.length > 0 && (
                  <Row label="Refused">
                    <ul className="list-disc pl-4">
                      {manifest.vsix.rejected.map((line) => (
                        <li key={line}>{line}</li>
                      ))}
                    </ul>
                  </Row>
                )}
                {struckOut.length > 0 && (
                  <Row label="Highlighting">
                    <ul className="list-disc pl-4">
                      {struckOut.map((one) => (
                        <li key={one.scopeName}>
                          {one.detail}
                          {grammarStatus.canRetry() && (
                            <button
                              type="button"
                              className="ml-2 rounded border border-[#2a2a2a] px-1.5 py-0.5 text-[11.5px] text-zinc-300 hover:bg-[#1d1d1d]"
                              onClick={() => grammarStatus.retry(one.scopeName)}
                            >
                              Retry highlighting
                            </button>
                          )}
                        </li>
                      ))}
                    </ul>
                  </Row>
                )}
                {(applied?.problems[id]?.length ?? 0) > 0 && (
                  <Row label="Not applied">
                    <ul className="list-disc pl-4">
                      {applied!.problems[id].map((line) => (
                        <li key={line}>{line}</li>
                      ))}
                    </ul>
                  </Row>
                )}
              </div>
            </Section>
          )}

          {tab === "changelog" &&
            (!extension?.hasChangelog ? (
              <p className="text-zinc-500">No changelog published.</p>
            ) : documents.changelog instanceof Error ? (
              <p className="text-red-400/90">
                The changelog could not be loaded: {documents.changelog.message}
              </p>
            ) : documents.changelog === undefined ? (
              <p className="text-zinc-500">Loading…</p>
            ) : (
              <ExtensionMarkdown text={documents.changelog ?? ""} label="Changelog" />
            ))}

          {tab === "information" && (
            <>
              <Section title="Extension information">
                <Row label="Identifier">{id}</Row>
                <Row label="Publisher">
                  {extension?.publisherDisplayName ?? manifest?.publisher ?? extension?.publisher}
                </Row>
                {manifest && <Row label="Installed version">{manifest.version}</Row>}
                {extension && <Row label="Latest version">{extension.version}</Row>}
                {extension?.publishedAt && (
                  <Row label="First published">{extension.publishedAt}</Row>
                )}
                {extension?.updatedAt && <Row label="Last updated">{extension.updatedAt}</Row>}
                {extension?.license && <Row label="License">{extension.license}</Row>}
                {extension?.downloads !== undefined && (
                  <Row label="Downloads">{extension.downloads.toLocaleString()}</Row>
                )}
                {extension?.rating !== undefined && <Row label="Rating">{extension.rating}</Row>}
                {extension?.repository && (
                  <Row label="Repository">
                    <button
                      className="text-indigo-400 hover:underline"
                      onClick={() =>
                        void openExternalUrl(extension.repository!).catch(() => undefined)
                      }
                    >
                      {extension.repository}
                    </button>
                  </Row>
                )}
                {extension?.homepage && (
                  <Row label="Homepage">
                    <button
                      className="text-indigo-400 hover:underline"
                      onClick={() =>
                        void openExternalUrl(extension.homepage!).catch(() => undefined)
                      }
                    >
                      {extension.homepage}
                    </button>
                  </Row>
                )}
                {entry?.provenance ? (
                  <>
                    <Row label="Installed from">
                      <span data-testid="extension-source">
                        {describeProvenance(entry.provenance)}
                      </span>
                    </Row>
                    {entry.provenance.sha256 && (
                      <Row label="Package SHA-256">
                        <span
                          data-testid="extension-package-sha256"
                          className="font-mono text-[11px] break-all"
                        >
                          {entry.provenance.sha256}
                        </span>
                        <span className="block text-[11px] text-zinc-500">
                          The package Yavin verified when it was installed
                          {entry.integrity?.state === "verified"
                            ? "; its installed files are checked against it."
                            : "; its installed files have not been verified against it."}
                        </span>
                      </Row>
                    )}
                  </>
                ) : (
                  extension && (
                    <Row label={entry ? "Source" : "Available from"}>
                      <span data-testid="extension-source">
                        {marketplace.getSnapshot().providerLabel}
                      </span>
                    </Row>
                  )
                )}
                {extension?.deprecated && (
                  <Row label="Deprecated">Its publisher marked it deprecated.</Row>
                )}
                {entry && <Row label="Installed in">{entry.origin}</Row>}
                {entry?.shadowed.map((copy) => (
                  <Row key={copy.folder} label="Shadowed copy">
                    <span data-testid="shadowed-copy">
                      {copy.folder}
                      {copy.version && ` (version ${copy.version})`} — {copy.reason}
                    </span>
                  </Row>
                ))}
                {listing.status === "error" && <Row label="Marketplace">{listing.error}</Row>}
              </Section>
              {extension && (
                <Section title="Versions">
                  {/* EXT-22: the versions are the marketplace being browsed, which need not be
                      where the installed copy came from -- two registries may publish the same
                      id. What that means is said rather than left to look like its history. */}
                  {entry?.provenance &&
                    !isOriginOf(marketplace.getSnapshot().providerLocation, entry.provenance) && (
                      <Row label="Another source">
                        <span data-testid="extension-versions-elsewhere">
                          These are the versions {marketplace.getSnapshot().providerLabel}{" "}
                          publishes, not the ones this copy was installed from (
                          {describeProvenance(entry.provenance)}). Installing one of them replaces
                          this copy with what is published here under the same id.
                        </span>
                      </Row>
                    )}
                  {extension.versions.map((v) => {
                    const fits = marketplace.compatibility(extension, v.version);
                    const current = manifest?.version === v.version;
                    return (
                      <Row key={v.version} label={v.version}>
                        <span className="flex flex-wrap items-center gap-2">
                          {v.publishedAt && <span className="text-zinc-500">{v.publishedAt}</span>}
                          {current ? (
                            <span className="text-emerald-400/90">Installed</span>
                          ) : fits.compatible ? (
                            <CardButton
                              label={`Install version ${v.version}`}
                              disabled={
                                !!operation || !!registryRefusal(trustNow, !!entry?.manifest.main)
                              }
                              title={registryRefusal(trustNow, !!entry?.manifest.main) ?? undefined}
                              onClick={() => report(installer.install(id, v.version))}
                            >
                              Install this version
                            </CardButton>
                          ) : (
                            <span className="text-amber-300/90">
                              Incompatible — {fits.reasons[0]}
                            </span>
                          )}
                        </span>
                      </Row>
                    );
                  })}
                </Section>
              )}
              {entry && (
                <details className="text-[12px] text-zinc-500">
                  <summary className="cursor-pointer select-none">Runtime diagnostics</summary>
                  <div className="mt-2">
                    <Row label="Runtime state">
                      {runtime?.state ?? "not activated in this workspace"}
                    </Row>
                    {runtime?.activationMs != null && (
                      <Row label="Activation">{runtime.activationMs} ms</Row>
                    )}
                    {runtime?.reason && <Row label="Reason">{runtime.reason}</Row>}
                    <Row label="Extension host">
                      {state.runtime.host} · generation {state.runtime.generation}
                    </Row>
                  </div>
                </details>
              )}
            </>
          )}
        </div>
      </div>
    </div>
  );
}
