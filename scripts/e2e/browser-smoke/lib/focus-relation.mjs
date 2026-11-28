// Where the focused element lies against an element in document order, the
// reading a Tab walk is judged by: inside it, before it, after it, or on
// neither side. The page returns the raw bits of
// `element.compareDocumentPosition(document.activeElement)` and Node
// classifies them here, so browser check 353 and the WebKitGTK driver
// `desktop-observations/tab-order-native.mjs` read a walk by one rule.

/// The bits of `Node.compareDocumentPosition`, which Node has no DOM to
/// name.
export const POSITION = { disconnected: 1, preceding: 2, following: 4, contains: 8, containedBy: 16 };

/// Where the focused element lies against the element, from
/// `element.compareDocumentPosition(active)`, or null when no element holds
/// the focus. An element that holds the element precedes it in document
/// order, yet a walk standing on it has not passed the element from either
/// side, so it reads as none, as the document element does.
export function relationOf(position) {
  if (position === null || position === undefined) return "none";
  if (position === 0 || position & POSITION.containedBy) return "inside";
  if (position & POSITION.contains) return "none";
  return position & POSITION.preceding ? "before" : "after";
}
