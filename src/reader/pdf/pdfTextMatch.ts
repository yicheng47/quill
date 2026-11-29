interface NormalizedCharOrigin {
  node: Text;
  startOffset: number;
  endOffset: number;
}

interface IndexedTextLayer {
  normalized: string;
  origins: NormalizedCharOrigin[];
}

function normalizeQuery(text: string): string {
  return text
    .normalize("NFKC")
    .replace(/\u00ad/g, "")
    .replace(/\s+/g, " ")
    .trim();
}

function isIgnoredElement(el: Element | null, root: HTMLElement): boolean {
  let cur: Element | null = el;
  while (cur && cur !== root) {
    if (
      cur.classList.contains("endOfContent") ||
      cur.getAttribute("role") === "img"
    ) {
      return true;
    }
    cur = cur.parentElement;
  }
  return false;
}

function indexTextLayer(textLayerEl: HTMLElement): IndexedTextLayer {
  const doc = textLayerEl.ownerDocument;
  const walker = doc.createTreeWalker(textLayerEl, NodeFilter.SHOW_TEXT);
  const chars: string[] = [];
  const origins: NormalizedCharOrigin[] = [];

  let prevHostElement: Element | null = null;
  let lastWasSpace = true;

  let current = walker.nextNode();
  while (current) {
    const textNode = current as Text;
    const parentEl = textNode.parentElement;
    if (!isIgnoredElement(parentEl, textLayerEl)) {
      const value = textNode.nodeValue ?? "";
      if (value.length > 0) {
        // PDF.js places lines/runs in distinct spans without trailing spaces;
        // insert a single virtual space between adjacent spans if needed.
        if (
          prevHostElement &&
          parentEl !== prevHostElement &&
          !lastWasSpace &&
          !/^\s/.test(value)
        ) {
          const prevOrigin = origins[origins.length - 1];
          if (prevOrigin) {
            chars.push(" ");
            origins.push({
              node: prevOrigin.node,
              startOffset: prevOrigin.endOffset,
              endOffset: prevOrigin.endOffset,
            });
            lastWasSpace = true;
          }
        }

        let i = 0;
        while (i < value.length) {
          const codePoint = value.codePointAt(i)!;
          const charLen = codePoint > 0xffff ? 2 : 1;
          const rawChar = value.slice(i, i + charLen);
          const nextIdx = i + charLen;

          if (rawChar === "\u00ad") {
            i = nextIdx;
            continue;
          }

          if (/\s/.test(rawChar)) {
            if (!lastWasSpace) {
              chars.push(" ");
              origins.push({ node: textNode, startOffset: i, endOffset: nextIdx });
              lastWasSpace = true;
            }
          } else {
            const folded = rawChar.normalize("NFKC");
            for (const cp of folded) {
              if (/\s/.test(cp)) {
                if (!lastWasSpace) {
                  chars.push(" ");
                  origins.push({ node: textNode, startOffset: i, endOffset: nextIdx });
                  lastWasSpace = true;
                }
              } else {
                // Keep a 1:1 mapping per UTF-16 code unit so String.indexOf offsets
                // align with `origins` even when astral / surrogate pairs are present.
                for (let u = 0; u < cp.length; u++) {
                  chars.push(cp[u]);
                  origins.push({ node: textNode, startOffset: i, endOffset: nextIdx });
                }
                lastWasSpace = false;
              }
            }
          }
          i = nextIdx;
        }
        prevHostElement = parentEl;
      }
    }
    current = walker.nextNode();
  }

  while (chars.length > 0 && chars[chars.length - 1] === " ") {
    chars.pop();
    origins.pop();
  }

  return { normalized: chars.join(""), origins };
}

function buildCaseFoldedIndex(indexed: IndexedTextLayer): {
  folded: string;
  toOriginIdx: number[];
} {
  const units: string[] = [];
  const toOriginIdx: number[] = [];
  let i = 0;
  while (i < indexed.normalized.length) {
    const cp = indexed.normalized.codePointAt(i)!;
    const cpLen = cp > 0xffff ? 2 : 1;
    const lower = indexed.normalized.slice(i, i + cpLen).toLowerCase();
    if (lower.length === cpLen) {
      for (let u = 0; u < lower.length; u++) {
        units.push(lower[u]);
        toOriginIdx.push(i + u);
      }
    } else {
      for (let u = 0; u < lower.length; u++) {
        units.push(lower[u]);
        toOriginIdx.push(u === lower.length - 1 ? i + cpLen - 1 : i);
      }
    }
    i += cpLen;
  }
  return { folded: units.join(""), toOriginIdx };
}

function buildCompactIndex(indexed: IndexedTextLayer): {
  compact: string;
  toOriginIdx: number[];
} {
  const units: string[] = [];
  const toOriginIdx: number[] = [];
  let i = 0;
  while (i < indexed.normalized.length) {
    const cp = indexed.normalized.codePointAt(i)!;
    const cpLen = cp > 0xffff ? 2 : 1;
    const raw = indexed.normalized.slice(i, i + cpLen);
    if (raw !== " " && raw !== "-") {
      const lower = raw.toLowerCase();
      if (lower.length === cpLen) {
        for (let u = 0; u < lower.length; u++) {
          units.push(lower[u]);
          toOriginIdx.push(i + u);
        }
      } else {
        for (let u = 0; u < lower.length; u++) {
          units.push(lower[u]);
          toOriginIdx.push(u === lower.length - 1 ? i + cpLen - 1 : i);
        }
      }
    }
    i += cpLen;
  }
  return { compact: units.join(""), toOriginIdx };
}

/**
 * Best-effort match of a legacy highlight's saved `text_content` against a PDF page's
 * rendered `.textLayer` DOM, returning a DOM `Range` when matched.
 */
export function findTextLayerMatchRange(
  textLayerEl: HTMLElement,
  targetText: string,
): Range | null {
  const query = normalizeQuery(targetText);
  if (!query) return null;

  const indexed = indexTextLayer(textLayerEl);
  if (!indexed.normalized) return null;

  let startIdx = indexed.normalized.indexOf(query);
  let endIdx = startIdx >= 0 ? startIdx + query.length - 1 : -1;

  if (startIdx < 0) {
    const lowerQuery = query.toLowerCase();
    const { folded, toOriginIdx } = buildCaseFoldedIndex(indexed);
    const foldedMatch = folded.indexOf(lowerQuery);
    if (foldedMatch >= 0) {
      startIdx = toOriginIdx[foldedMatch];
      endIdx = toOriginIdx[foldedMatch + lowerQuery.length - 1];
    }
  }

  if (startIdx < 0) {
    // Secondary fallback: ignore spaces and line-break hyphens.
    const compactQuery = query.replace(/[\s-]+/g, "").toLowerCase();
    if (compactQuery.length >= 3) {
      const { compact, toOriginIdx } = buildCompactIndex(indexed);
      const compactMatch = compact.indexOf(compactQuery);
      if (compactMatch >= 0) {
        startIdx = toOriginIdx[compactMatch];
        endIdx = toOriginIdx[compactMatch + compactQuery.length - 1];
      }
    }
  }

  if (startIdx < 0 || endIdx < startIdx || endIdx >= indexed.origins.length) {
    return null;
  }

  const startOrigin = indexed.origins[startIdx];
  const endOrigin = indexed.origins[endIdx];
  if (!startOrigin || !endOrigin) return null;

  try {
    const range = textLayerEl.ownerDocument.createRange();
    range.setStart(startOrigin.node, startOrigin.startOffset);
    range.setEnd(endOrigin.node, endOrigin.endOffset);
    return range;
  } catch {
    return null;
  }
}
