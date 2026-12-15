/**
 * Extensions' TextMate grammars, tokenizing in a worker of their own (EXT-25): a grammar's
 * patterns are third-party regular expressions, so they never run on the window's thread. The
 * window ends this worker when a document takes too long (`declarativeMonaco.ts`).
 *
 * In: `{type: "grammars", grammars}` (every enabled grammar), then `{type: "tokenize", id,
 * scopeName, text}`. Out: `{type: "started", id}` before any work on a job, then
 * `{type: "tokens", id, lines, partial}` or `{type: "tokens", id, error}`, and
 * `{type: "problems", problems}` after grammars are given.
 *
 * The `started` acknowledgement is what lets the window time execution rather than the wait
 * (FEXT-5.1): a job sits in this worker's event loop behind whatever is running, and from
 * outside there is no telling the two apart.
 */
import { createTokenizer, type GrammarSource } from "../services/extensions/textmate";

let tokenizer: ReturnType<typeof createTokenizer> | null = null;

self.onmessage = (event: MessageEvent) => {
  const message = event.data as
    | { type: "grammars"; grammars: GrammarSource[] }
    | { type: "tokenize"; id: number; scopeName: string; text: string };
  if (message.type === "grammars") {
    tokenizer = createTokenizer(message.grammars);
    self.postMessage({ type: "problems", problems: tokenizer.problems });
    return;
  }
  // Before any work, and before anything that could throw: the window is timing from here.
  self.postMessage({ type: "started", id: message.id });
  try {
    if (!tokenizer) throw new Error("No grammars were given.");
    const result = tokenizer.tokenize(message.scopeName, message.text);
    self.postMessage({ type: "tokens", id: message.id, ...result });
  } catch (error) {
    self.postMessage({
      type: "tokens",
      id: message.id,
      error: String((error as Error).message ?? error),
    });
  }
};
