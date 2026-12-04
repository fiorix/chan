import type { SerNode, SerTab } from "./tabs.svelte";

/// A retained exit restores its non-terminal content, never a replacement
/// shell. Co-view applies keep terminal slots but remove attach ids: matching
/// output views survive and unmatched slots cannot spawn through reconcile.
export function retainedTerminalLayout(node: SerNode, boot: boolean): SerNode {
  if (node.k === "s") return { ...node, a: retainedTerminalLayout(node.a, boot), b: retainedTerminalLayout(node.b, boot) };
  const tabs = (items: SerTab[]): SerTab[] => boot
    ? items.filter((tab) => tab.k !== "t")
    : items.map((tab) => {
      if (tab.k !== "t") return tab;
      const copy = { ...tab };
      delete copy.tsid;
      return copy;
    });
  return { ...node, t: tabs(node.t), ...(node.bt ? { bt: tabs(node.bt) } : {}) };
}
