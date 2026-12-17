/**
 * Merge-conflict engine (WS10): classification from Git's unmerged codes, conflict-marker parsing
 * (two-way and diff3), per-region resolution, rebuild, and progress. Pure fixtures; no Git.
 */
import assert from "node:assert/strict";
import test from "node:test";
import {
  FILE_LEVEL_LABELS,
  applyResolutions,
  classifyConflict,
  fileLevelChoices,
  hasConflictMarkers,
  parseConflicts,
  regionSideLines,
  resolutionProgress,
  resolveRegionLines,
  type Choice,
} from "./conflict.ts";

test("classifyConflict names every unmerged state and its available sides", () => {
  assert.deepEqual(classifyConflict("UU"), {
    type: "both-modified",
    sides: { base: true, current: true, incoming: true },
    fileLevel: false,
    label: "Both modified",
  });
  assert.equal(classifyConflict("AA")!.type, "both-added");
  assert.equal(classifyConflict("AA")!.sides.base, false, "both-added has no base");
  assert.equal(classifyConflict("AU")!.type, "added-by-us");
  assert.equal(classifyConflict("AU")!.fileLevel, true, "a one-sided add is file-level");
  assert.equal(classifyConflict("UA")!.type, "added-by-them");
  assert.equal(classifyConflict("UD")!.type, "deleted-by-them");
  assert.equal(classifyConflict("DU")!.type, "deleted-by-us");
  assert.equal(classifyConflict("DD")!.fileLevel, true);
  assert.equal(classifyConflict(" M"), null, "a normal modified file is not a conflict");
});

const TWO_WAY = [
  "line 1",
  "<<<<<<< HEAD",
  "ours a",
  "ours b",
  "=======",
  "theirs a",
  ">>>>>>> feature",
  "line 2",
  "",
].join("\n");

test("parseConflicts reads a two-way region with its sides, labels and line span", () => {
  const parsed = parseConflicts(TWO_WAY);
  assert.equal(parsed.regions.length, 1);
  const r = parsed.regions[0]!;
  assert.deepEqual(r.current, ["ours a", "ours b"]);
  assert.deepEqual(r.incoming, ["theirs a"]);
  assert.equal(r.base, null, "no diff3 base section");
  assert.equal(r.currentLabel, "HEAD");
  assert.equal(r.incomingLabel, "feature");
  assert.equal(r.startLine, 2);
  assert.equal(r.endLine, 7);
  assert.deepEqual(parseConflicts("a\nb\n").regions, [], "a file with no markers has no regions");
});

test("parseConflicts reads a diff3 base section", () => {
  const diff3 = [
    "<<<<<<< HEAD",
    "ours",
    "||||||| base",
    "original",
    "=======",
    "theirs",
    ">>>>>>> feature",
  ].join("\n");
  const r = parseConflicts(diff3).regions[0]!;
  assert.deepEqual(r.base, ["original"]);
  assert.deepEqual(r.current, ["ours"]);
  assert.deepEqual(r.incoming, ["theirs"]);
});

test("an unterminated conflict marker is treated as plain text, not a region", () => {
  const parsed = parseConflicts("a\n<<<<<<< HEAD\nours\nno end marker\n");
  assert.equal(parsed.regions.length, 0);
  assert.equal(applyResolutions(parsed, new Map()), "a\n<<<<<<< HEAD\nours\nno end marker\n");
});

test("resolveRegionLines returns each side; Accept Both is current then incoming", () => {
  const r = parseConflicts(TWO_WAY).regions[0]!;
  assert.deepEqual(resolveRegionLines(r, "current"), ["ours a", "ours b"]);
  assert.deepEqual(resolveRegionLines(r, "incoming"), ["theirs a"]);
  assert.deepEqual(resolveRegionLines(r, "both"), ["ours a", "ours b", "theirs a"]);
  // Base with no diff3 base keeps the markers rather than fabricating a side.
  assert.ok(resolveRegionLines(r, "base").some((l) => l.startsWith("<<<<<<<")));
});

test("applyResolutions rebuilds the file; unresolved regions keep their markers", () => {
  const parsed = parseConflicts(TWO_WAY);
  assert.equal(
    applyResolutions(parsed, new Map([[0, "current"]])),
    "line 1\nours a\nours b\nline 2\n",
  );
  assert.equal(applyResolutions(parsed, new Map([[0, "incoming"]])), "line 1\ntheirs a\nline 2\n");
  assert.equal(
    applyResolutions(parsed, new Map([[0, "both"]])),
    "line 1\nours a\nours b\ntheirs a\nline 2\n",
  );
  // No choice → the markers stay (the file remains unresolved there).
  assert.ok(applyResolutions(parsed, new Map()).includes("<<<<<<< HEAD"));
});

test("multiple regions resolve independently without touching each other or surrounding text", () => {
  const text = [
    "top",
    "<<<<<<< HEAD",
    "A-ours",
    "=======",
    "A-theirs",
    ">>>>>>> f",
    "middle",
    "<<<<<<< HEAD",
    "B-ours",
    "=======",
    "B-theirs",
    ">>>>>>> f",
    "bottom",
  ].join("\n");
  const parsed = parseConflicts(text);
  assert.equal(parsed.regions.length, 2);
  const resolved = applyResolutions(
    parsed,
    new Map<number, Choice>([
      [0, "incoming"],
      [1, "current"],
    ]),
  );
  assert.equal(resolved, "top\nA-theirs\nmiddle\nB-ours\nbottom");
});

test("resolutionProgress counts decided vs. remaining regions; re-resolution updates it", () => {
  const parsed = parseConflicts(
    [
      "<<<<<<< HEAD",
      "a",
      "=======",
      "b",
      ">>>>>>> f",
      "x",
      "<<<<<<< HEAD",
      "c",
      "=======",
      "d",
      ">>>>>>> f",
    ].join("\n"),
  );
  assert.deepEqual(resolutionProgress(parsed, new Map()), { total: 2, resolved: 0, unresolved: 2 });
  const choices = new Map<number, Choice>([[0, "current"]]);
  assert.deepEqual(resolutionProgress(parsed, choices), { total: 2, resolved: 1, unresolved: 1 });
  choices.set(0, "manual"); // revising a decision back to manual
  assert.deepEqual(resolutionProgress(parsed, choices), { total: 2, resolved: 0, unresolved: 2 });
});

test("regionSideLines maps a region to the editor line ranges of each side (two-way and diff3)", () => {
  // TWO_WAY: <<< at 2, ours a/b at 3-4, ===== at 5, theirs a at 6, >>> at 7.
  const two = regionSideLines(parseConflicts(TWO_WAY).regions[0]!);
  assert.deepEqual(
    [two.currentStart, two.currentEnd, two.incomingStart, two.incomingEnd],
    [3, 4, 6, 6],
  );
  assert.ok(two.baseEnd < two.baseStart, "no base side");
  // diff3: <<< 1, ours 2, ||| 3, original 4, === 5, theirs 6, >>> 7.
  const diff3 = parseConflicts(
    [
      "<<<<<<< HEAD",
      "ours",
      "||||||| base",
      "original",
      "=======",
      "theirs",
      ">>>>>>> feature",
    ].join("\n"),
  ).regions[0]!;
  const r = regionSideLines(diff3);
  assert.deepEqual(
    [r.currentStart, r.currentEnd, r.baseStart, r.baseEnd, r.incomingStart, r.incomingEnd],
    [2, 2, 4, 4, 6, 6],
  );
});

test("hasConflictMarkers detects remaining markers after a partial hand edit", () => {
  assert.equal(hasConflictMarkers("no markers here\n"), false);
  assert.equal(hasConflictMarkers(TWO_WAY), true);
});

// With core.autocrlf=true (the Git for Windows default) Git writes the file, markers included,
// with CRLF. Read raw -- a conflicted file that is not open in a tab -- every line keeps its CR.
test("GIT-2 a CRLF file's markers are recognised and each choice resolves to that side alone", () => {
  const crlf = [
    "top",
    "<<<<<<< HEAD",
    "ours",
    "=======",
    "theirs",
    ">>>>>>> feature",
    "end",
    "",
  ].join("\r\n");
  const parsed = parseConflicts(crlf);
  assert.equal(parsed.regions.length, 1);
  const [region] = parsed.regions;
  assert.deepEqual(region!.current, ["ours\r"]);
  assert.deepEqual(region!.incoming, ["theirs\r"]);
  assert.equal(region!.currentLabel, "HEAD");
  assert.equal(region!.incomingLabel, "feature");
  assert.ok(hasConflictMarkers(crlf));
  const pick = (choice: "current" | "incoming" | "both") =>
    applyResolutions(parsed, new Map([[0, choice]]));
  assert.equal(pick("current"), "top\r\nours\r\nend\r\n");
  assert.equal(pick("incoming"), "top\r\ntheirs\r\nend\r\n");
  assert.equal(pick("both"), "top\r\nours\r\ntheirs\r\nend\r\n");
  for (const choice of ["current", "incoming", "both"] as const)
    assert.equal(hasConflictMarkers(pick(choice)), false, choice);
});

test("GIT-2 an unresolved region of a CRLF file is put back with its line endings, diff3 base included", () => {
  const crlf = [
    "<<<<<<< HEAD",
    "ours",
    "||||||| base",
    "was",
    "=======",
    "theirs",
    ">>>>>>> feature",
    "",
  ].join("\r\n");
  const parsed = parseConflicts(crlf);
  assert.deepEqual(parsed.regions[0]!.base, ["was\r"]);
  // The parser does not keep the diff3 base label, so it is the one thing not put back.
  assert.equal(applyResolutions(parsed, new Map()), crlf.replace("||||||| base", "|||||||"));
  const lf = crlf.replaceAll("\r\n", "\n");
  assert.equal(
    applyResolutions(parseConflicts(lf), new Map()),
    lf.replace("||||||| base", "|||||||"),
  );
});

test("GIT-11.3 every unmerged state has exactly the file-level actions that make sense for it", () => {
  // All seven, so the table cannot quietly gain or lose a case.
  assert.deepEqual(fileLevelChoices("both-deleted"), ["confirm-deletion"]);
  assert.deepEqual(fileLevelChoices("deleted-by-them"), ["keep-file", "delete-file"]);
  assert.deepEqual(fileLevelChoices("deleted-by-us"), ["keep-file", "delete-file"]);
  assert.deepEqual(fileLevelChoices("added-by-us"), ["keep-file", "delete-file"]);
  assert.deepEqual(fileLevelChoices("added-by-them"), ["keep-file", "delete-file"]);
  assert.deepEqual(fileLevelChoices("both-added"), ["keep-ours", "keep-theirs"]);

  // Never file-level: a both-modified conflict has two content sides and real regions to merge,
  // and this returning nothing for it is the assertion that the table does not widen into the
  // case that has actual work to do.
  assert.deepEqual(fileLevelChoices("both-modified"), []);
  // Nor does a both-added that *does* have markers -- Git wrote regions, so they are merged.
  assert.deepEqual(fileLevelChoices("both-added", true), []);
  // And every other type ignores the regions flag: whether a deletion is agreed to has nothing
  // to do with what is in a file that may not exist.
  for (const type of [
    "both-deleted",
    "deleted-by-them",
    "deleted-by-us",
    "added-by-us",
    "added-by-them",
  ] as const)
    assert.deepEqual(fileLevelChoices(type, true), fileLevelChoices(type, false), type);
});

test("GIT-11.3 anything the classification calls file-level has something to do about it", () => {
  // The invariant that matters: `fileLevel` is what makes the session ready with no regions, so a
  // type that is file-level with nothing on offer would report itself resolvable and then have no
  // way to be resolved -- the dead end this issue is about.
  for (const code of ["UU", "AA", "DD", "AU", "UA", "DU", "UD"]) {
    const classification = classifyConflict(code)!;
    if (classification.fileLevel)
      assert.ok(
        fileLevelChoices(classification.type).length > 0,
        `${code} (${classification.type}) is file-level with nothing to do about it`,
      );
  }

  // The converse does *not* hold, and that is deliberate. `both-added` has two content sides, so
  // it is not file-level in the classification's sense -- but when Git wrote no markers (a binary
  // both-added) neither side can be merged into the other and the file is picked whole. So it is
  // the one type with choices and `fileLevel: false`.
  const bothAdded = classifyConflict("AA")!;
  assert.equal(bothAdded.fileLevel, false, "two content sides: not file-level");
  assert.deepEqual(fileLevelChoices(bothAdded.type, false), ["keep-ours", "keep-theirs"]);
  assert.deepEqual(fileLevelChoices(bothAdded.type, true), [], "with markers it merges normally");
  // And it is the *only* such type, so the exception cannot spread unnoticed.
  const exceptions = (["UU", "AA", "DD", "AU", "UA", "DU", "UD"] as const)
    .map((code) => classifyConflict(code)!)
    .filter((c) => !c.fileLevel && fileLevelChoices(c.type).length > 0)
    .map((c) => c.type);
  assert.deepEqual(exceptions, ["both-added"]);
});

test("GIT-11.3 each file-level action is labelled and says what it does to the index", () => {
  const every = new Set(
    (["UU", "AA", "DD", "AU", "UA", "DU", "UD"] as const).flatMap((code) =>
      fileLevelChoices(classifyConflict(code)!.type),
    ),
  );
  // Every choice any type offers has an entry, and no entry is for a choice nothing offers.
  assert.deepEqual([...every].sort(), Object.keys(FILE_LEVEL_LABELS).sort());
  for (const [choice, { label, detail }] of Object.entries(FILE_LEVEL_LABELS)) {
    assert.ok(label.length > 0 && detail.length > 0, choice);
    // The detail is there because "Keep this file" does not say which file state gets staged.
    assert.match(detail, /index|disk|stage/i, `${choice}: ${detail}`);
  }
});

test("GIT-11.3 the sides a conflict has are the stages Git holds for it", () => {
  // What the panel gates Ours and Theirs on: Ours is stage 2 (current) and Theirs is stage 3
  // (incoming). Offering both unconditionally gave two buttons that could only fail.
  const sides = (code: string) => classifyConflict(code)!.sides;
  assert.deepEqual(sides("UU"), { base: true, current: true, incoming: true });
  // Both sides deleted it: neither side has content, so neither button belongs.
  assert.deepEqual(sides("DD"), { base: true, current: false, incoming: false });
  // They deleted it, we kept it: Ours only.
  assert.equal(sides("UD").current, true);
  assert.equal(sides("UD").incoming, false);
  // We deleted it, they kept it: Theirs only.
  assert.equal(sides("DU").current, false);
  assert.equal(sides("DU").incoming, true);
  // Added on one side only: that side only.
  assert.equal(sides("AU").current, true);
  assert.equal(sides("AU").incoming, false);
  assert.equal(sides("UA").current, false);
  assert.equal(sides("UA").incoming, true);
});
