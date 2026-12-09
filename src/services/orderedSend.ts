/**
 * Messages to a server process, handed over in the order they were sent (LANG-1).
 *
 * Each message to a language server or a debug adapter is its own native call, and native calls
 * run on a pool: two started one after the other can arrive in either order. A large `didOpen`
 * followed at once by a small request could reach the server second, which then answered about
 * a document it had not been told of, and its view of the text was wrong from there on with no
 * error anywhere. The same went for `setBreakpoints` and `configurationDone` to an adapter.
 *
 * Here a message is not handed over until the one before it has been accepted, so the order on
 * the wire is the order of the calls. One that fails rejects only its own promise: the next is
 * still sent, as it would have been.
 */
export function orderedSender<M>(
  send: (message: M) => Promise<unknown>,
): (message: M) => Promise<void> {
  let last: Promise<unknown> = Promise.resolve();
  return (message) => {
    const mine = last.then(
      () => send(message),
      () => send(message),
    );
    last = mine;
    return mine.then(() => undefined);
  };
}
