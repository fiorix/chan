// Which of many lines a text holds, whole or inside a longer line, found
// for all of them at once. Overwrite server text asks it of every line of
// each run of lines it replaces (`linesTakenOut` in docSync.svelte.ts), and
// one run can span nearly all of a large text: looking for each line in
// every line of the run's replacement costs the product of their counts,
// tens of seconds on a file of 64,000 lines, with the page frozen.

/// The lines of `sought` that a line of `within` holds, whole or as part of
/// a longer line: each `line` for which `within.some((w) => w.includes(line))`.
/// A line held whole is found in a set. The rest are looked for together in
/// one pass over `within` (Aho-Corasick), so the cost grows with the length
/// of the lines rather than the product of their counts, and the automaton
/// takes some 20 bytes a character of the lines looked for.
export function linesHeld(sought: Iterable<string>, within: readonly string[]): Set<string> {
  const held = new Set<string>();
  const whole = new Set(within);
  const rest = new Set<string>();
  for (const line of sought) (whole.has(line) ? held : rest).add(line);
  // Every line holds the empty one.
  if (rest.delete("") && within.length > 0) held.add("");
  if (rest.size === 0) return held;

  // The trie of the lines looked for, built a depth at a time from the
  // lines in code unit order: ids go shallow first, and node n's children
  // are ids kids[n] to kids[n + 1] - 1 in the order of `unit`, the code unit
  // that leads to each. `ends` is the index of the line a node ends, or -1.
  // `fail` is the node of the longest proper suffix of a node's text that
  // the trie holds, and `out` the nearest node along those links that ends
  // a line, or -1. A node's are set when it is made, from nodes made before.
  const lines = [...rest].sort();
  let size = 1;
  for (const line of lines) size += line.length;
  const unit = new Uint16Array(size);
  const kids = new Int32Array(size + 1);
  const ends = new Int32Array(size).fill(-1);
  const fail = new Int32Array(size);
  const out = new Int32Array(size).fill(-1);
  const child = (node: number, code: number): number => {
    let lo = kids[node]!;
    let hi = kids[node + 1]! - 1;
    while (lo <= hi) {
      const mid = (lo + hi) >> 1;
      const at = unit[mid]!;
      if (at === code) return mid;
      if (at < code) lo = mid + 1;
      else hi = mid - 1;
    }
    return -1;
  };
  // The nodes of one depth are a run of ids from `first`, and node
  // first + i holds the lines from[i] to to[i] - 1, which share its text.
  let made = 1;
  let first = 0;
  let from = [0];
  let to = [lines.length];
  for (let depth = 0; from.length > 0; depth++) {
    const nextFrom: number[] = [];
    const nextTo: number[] = [];
    for (let i = 0; i < from.length; i++) {
      const node = first + i;
      kids[node] = made;
      let a = from[i]!;
      const b = to[i]!;
      // The line this node ends sorts first among the lines it holds.
      if (lines[a]!.length === depth) a += 1;
      while (a < b) {
        const code = lines[a]!.charCodeAt(depth);
        let z = a + 1;
        while (z < b && lines[z]!.charCodeAt(depth) === code) z += 1;
        const kid = made++;
        unit[kid] = code;
        if (lines[a]!.length === depth + 1) ends[kid] = a;
        let suffix = 0;
        if (node !== 0) {
          let f = fail[node]!;
          let step = child(f, code);
          while (step === -1 && f !== 0) {
            f = fail[f]!;
            step = child(f, code);
          }
          if (step !== -1) suffix = step;
        }
        fail[kid] = suffix;
        out[kid] = ends[suffix] !== -1 ? suffix : out[suffix]!;
        nextFrom.push(a);
        nextTo.push(z);
        a = z;
      }
      kids[node + 1] = made;
    }
    first += from.length;
    from = nextFrom;
    to = nextTo;
  }

  // Each line of `within` is read from the root, since no line looked for
  // spans two. A node's chain of `out` links is walked only until a node
  // already found: every node past it was found with it.
  const found = new Uint8Array(made);
  let left = lines.length;
  for (const line of within) {
    let node = 0;
    for (let i = 0; i < line.length && left > 0; i++) {
      const code = line.charCodeAt(i);
      let step = child(node, code);
      while (step === -1 && node !== 0) {
        node = fail[node]!;
        step = child(node, code);
      }
      node = step === -1 ? 0 : step;
      for (let m = ends[node] !== -1 ? node : out[node]!; m !== -1 && found[m] === 0; m = out[m]!) {
        found[m] = 1;
        held.add(lines[ends[m]!]!);
        left -= 1;
      }
    }
    if (left === 0) break;
  }
  return held;
}
