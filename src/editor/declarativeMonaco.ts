/**
 * Extensions' colour themes and snippets in the editor (EXT-04), from the declarative store
 * (`services/extensions/declarative.ts`) -- data only; nothing here runs extension code.
 *
 * - **Themes** are defined in Monaco (under `monacoThemeName`'s escaped names) by the editor,
 *   before it is created; the theme setting offers them through `followContributedThemes`
 *   (`themes.ts`), which needs no Monaco -- so the window never loads it early. Monaco cannot
 *   forget a defined theme; one whose extension is gone leaves the list, and the editor falls
 *   back to Yavin Dark.
 * - **Snippets** are one completion provider per Monaco language that has any, offering each
 *   snippet only in documents of its own (Yavin) language: TypeScript snippets never appear in
 *   a TSX file that shares Monaco's TypeScript tokenizer. Providers come and go with the store.
 */
import { monaco } from "./monaco";
import {
  editorModelOf,
  extensionMayColour,
  isStandIn,
  monacoLanguage,
  markContributedLanguage,
} from "./monacoHost";
import TextMateWorker from "./textmate.worker?worker";
import {
  createGrammarWorker,
  TIMEOUT_STRIKES,
  TOKENIZE_TIMEOUT_MS,
  type GrammarWorkerPort,
} from "../services/extensions/grammarWorker.ts";
import { appliedContributionKey, SCOPE_TOKENS } from "../services/extensions/declarative";
import { grammarStatus as windowGrammarStatus } from "../services/extensions/grammarStatus.ts";
import type { GrammarStatus } from "../services/extensions/grammarStatus.ts";
import { monacoThemeName } from "./themes";
import type { EditorModelBridge } from "../services/editorModelBridge";
import type {
  DeclarativeContributions,
  GrammarDefinition,
  SnippetDefinition,
} from "../services/extensions/declarative";

/**
 * Keeps Monaco's extension themes in step with the store: run by the editor, where Monaco is
 * loaded anyway (the window offers them through `followContributedThemes`, without Monaco).
 */
export function defineDeclarativeThemes(store: DeclarativeContributions): () => void {
  const apply = () => {
    for (const theme of store.getSnapshot().themes) {
      try {
        monaco.editor.defineTheme(monacoThemeName(theme.id), {
          base: theme.base,
          inherit: true,
          rules: theme.rules,
          colors: theme.colors,
        });
      } catch (error) {
        console.warn(
          `${theme.extensionId}: theme "${theme.label}" was not applied: ${String(error)}`,
        );
      }
    }
  };
  apply();
  return store.subscribe(apply);
}

/** Offers extensions' snippets in the editor, for their own languages. */
export function attachDeclarativeSnippets(
  bridge: EditorModelBridge,
  store: DeclarativeContributions,
): () => void {
  const registered = new Map<string, monaco.IDisposable>();
  let byLanguage = new Map<string, SnippetDefinition[]>();
  const languageOf = (model: monaco.editor.ITextModel) => {
    const bridged = editorModelOf(model);
    return bridged ? bridge.documentOf(bridged)?.languageId : undefined;
  };
  const provider: monaco.languages.CompletionItemProvider = {
    provideCompletionItems(model, position) {
      const language = languageOf(model);
      const snippets = language ? (byLanguage.get(language) ?? []) : [];
      const word = model.getWordUntilPosition(position);
      const range = {
        startLineNumber: position.lineNumber,
        endLineNumber: position.lineNumber,
        startColumn: word.startColumn,
        endColumn: word.endColumn,
      };
      return {
        suggestions: snippets.map((snippet) => ({
          label: snippet.prefix,
          kind: monaco.languages.CompletionItemKind.Snippet,
          detail: `${snippet.name} (${snippet.extensionId})`,
          documentation: snippet.description ?? undefined,
          insertText: snippet.body,
          insertTextRules: monaco.languages.CompletionItemInsertTextRule.InsertAsSnippet,
          range,
        })),
      };
    },
  };
  const apply = () => {
    byLanguage = new Map();
    for (const snippet of store.getSnapshot().snippets)
      byLanguage.set(snippet.language, [...(byLanguage.get(snippet.language) ?? []), snippet]);
    const wanted = new Set([...byLanguage.keys()].map(monacoLanguage));
    for (const [language, registration] of registered)
      if (!wanted.has(language)) {
        registration.dispose();
        registered.delete(language);
      }
    for (const language of wanted)
      if (!registered.has(language))
        registered.set(
          language,
          monaco.languages.registerCompletionItemProvider(language, provider),
        );
  };
  apply();
  const unsubscribe = store.subscribe(apply);
  return () => {
    unsubscribe();
    for (const registration of registered.values()) registration.dispose();
    registered.clear();
  };
}

// --- Languages and grammars (EXT-25) ------------------------------------------------------------

/**
 * Extensions' languages in the editor (EXT-25): each contributed language Yavin has no
 * tokenizer of its own for becomes a Monaco language with its configuration, and -- when it has
 * a grammar -- semantic tokens from the grammar worker. Open documents of such a language are
 * switched to it. Data only; the grammars run in their worker.
 */
export function attachDeclarativeLanguages(
  bridge: EditorModelBridge,
  store: DeclarativeContributions,
  report: (extensionId: string, problem: string) => void = (id, problem) =>
    console.warn(`${id}: ${problem}`),
  /** Where a struck-out grammar is reported for the Extensions view to show (FEXT-5.2). */
  status: GrammarStatus = windowGrammarStatus,
): { dispose: () => void; retryGrammar: (scopeName: string) => void } {
  const registrations: monaco.IDisposable[] = [];
  /** Which extension contributed each grammar, so a strike-out is reported against its owner. */
  const owners = new Map<string, string>();
  const worker = createGrammarWorker({
    // Vite's `?worker` default export is a `Worker` constructor; the service wants a maker, so
    // that a test can give it something that is not a worker at all (FEXT-5.1).
    spawn: () => new TextMateWorker() as unknown as GrammarWorkerPort,
    onProblems: (problems) => {
      for (const problem of problems) console.warn(`Grammar: ${problem}`);
    },
    onUnresponsive: () => console.warn("Grammar: the tokenizing worker did not answer; restarted."),
    // FEXT-5.1: said once, when the grammar has run out of chances -- and said of the grammar
    // that was running, with the size of the document that did it.
    onStruckOut: (scopeName, length) => {
      const detail = `The grammar ${scopeName} took longer than ${TOKENIZE_TIMEOUT_MS / 1000} s on ${TIMEOUT_STRIKES} documents (the last of ${length} characters), so it is not colouring documents for now.`;
      const extensionId = owners.get(scopeName) ?? scopeName;
      report(extensionId, detail);
      // FEXT-5.2: and said where the user can see it, beside a button that tries again.
      status.record({ scopeName, extensionId, detail });
    },
  });
  let applied = "";
  const legend = { tokenTypes: [...SCOPE_TOKENS], tokenModifiers: [] as string[] };
  /**
   * Fired when what a grammar would answer has changed -- an update, or a retry. Monaco caches
   * a model's semantic tokens until a provider says otherwise, so without this an updated
   * grammar reached only documents someone happened to edit afterwards (FEXT-5.2).
   */
  const grammarsChanged = new monaco.Emitter<void>();
  const apply = () => {
    const { languages, grammars } = store.getSnapshot();
    // Includes each contribution's installed copy, so an update -- same ids, same paths, new
    // content -- is a different key and is registered again (FEXT-5.2).
    const key = appliedContributionKey({ languages, grammars });
    if (key === applied) return;
    const changed = applied !== "";
    applied = key;
    for (const one of registrations.splice(0)) one.dispose();
    const known = new Set(monaco.languages.getLanguages().map((one) => one.id));
    owners.clear();
    for (const grammar of grammars) owners.set(grammar.scopeName, grammar.extensionId);
    const grammarOf = new Map<string, GrammarDefinition>();
    for (const grammar of grammars)
      if (grammar.language && !grammarOf.has(grammar.language))
        grammarOf.set(grammar.language, grammar);
    const used = new Set<string>();
    for (const language of languages) {
      if (!extensionMayColour(language.id)) continue;
      const grammar = grammarOf.get(language.id);
      // A stand-in (TOML's INI colours) gives way only to a grammar of the language's own.
      if (isStandIn(language.id) && !grammar) continue;
      if (!known.has(language.id))
        monaco.languages.register({ id: language.id, aliases: [...language.aliases] });
      used.add(language.id);
      if (language.config)
        try {
          registrations.push(
            monaco.languages.setLanguageConfiguration(
              language.id,
              language.config as monaco.languages.LanguageConfiguration,
            ),
          );
        } catch (error) {
          report(
            language.extensionId,
            `The language configuration of ${language.id} was not applied: ${String(error)}`,
          );
        }
      if (grammar)
        registrations.push(
          monaco.languages.registerDocumentSemanticTokensProvider(language.id, {
            getLegend: () => legend,
            onDidChange: grammarsChanged.event,
            async provideDocumentSemanticTokens(
              model: monaco.editor.ITextModel,
              _lastResultId: string | null,
              token: monaco.CancellationToken,
            ) {
              void _lastResultId;
              const result = await worker.tokenize(
                grammar.scopeName,
                model.uri.toString(),
                model.getValue(),
                token,
              );
              if (!result) return null;
              const data: number[] = [];
              let previousLine = 0;
              let previousStart = 0;
              result.lines.forEach((tokens, line) => {
                for (let i = 0; i < tokens.length; i += 3) {
                  const deltaLine = line - previousLine;
                  data.push(
                    deltaLine,
                    deltaLine ? tokens[i] : tokens[i] - previousStart,
                    tokens[i + 1],
                    tokens[i + 2],
                    0,
                  );
                  previousLine = line;
                  previousStart = tokens[i];
                }
              });
              return { data: new Uint32Array(data) };
            },
            releaseDocumentSemanticTokens() {},
          }),
        );
    }
    for (const language of languages) markContributedLanguage(language.id, used.has(language.id));
    // Every grammar, dropped ones included: `setGrammars` decides which still count against
    // themselves, and it is where an updated copy's strikes are cleared (FEXT-5.2).
    worker.setGrammars(grammars);
    // A grammar that is no longer contributed has nothing left to report: its strikes were
    // cleared by `setGrammars`, so a stale "not colouring documents" would be a lie.
    status.keepOnly(grammars.map((one) => one.scopeName));
    // Documents already open in a language now contributed show it.
    for (const model of monaco.editor.getModels()) {
      const bridged = editorModelOf(model);
      const languageId = bridged ? bridge.documentOf(bridged)?.languageId : undefined;
      if (languageId && used.has(languageId) && model.getLanguageId() !== languageId)
        monaco.editor.setModelLanguage(model, languageId);
    }
    // Not on the first apply: nothing has been tokenized yet, so there is nothing to redo.
    if (changed) grammarsChanged.fire();
  };
  apply();
  const unsubscribe = store.subscribe(apply);
  const unprovide = status.provide((scopeName) => {
    worker.retry(scopeName);
    grammarsChanged.fire();
  });
  return {
    /**
     * "Retry highlighting": gives a struck-out grammar its chances back and asks the editor for
     * the documents it colours again, without waiting for an edit or an update.
     */
    retryGrammar(scopeName: string) {
      worker.retry(scopeName);
      grammarsChanged.fire();
    },
    dispose() {
      unsubscribe();
      unprovide();
      for (const one of registrations.splice(0)) one.dispose();
      grammarsChanged.dispose();
      worker.dispose();
    },
  };
}

/** Which languages the attachment is colouring, for a caller that wants to know. */
export type DeclarativeLanguages = ReturnType<typeof attachDeclarativeLanguages>;
