function escapeHtml(value: string): string {
  return value
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

function safeUrl(value: string): string | null {
  const url = value.trim();
  if (/^(https?:\/\/|mailto:)/i.test(url)) return url;
  return null;
}

function renderInline(raw: string, mentionNames: string[]): string {
  const codeSpans: string[] = [];
  let text = raw.replace(/`([^`\n]+)`/g, (_match, code: string) => {
    const token = `\u0000${codeSpans.length}\u0000`;
    codeSpans.push(`<code>${escapeHtml(code)}</code>`);
    return token;
  });

  text = escapeHtml(text);
  text = text.replace(/!\[([^\]]*)\]\(([^)\s]+)\)/g, (_match, alt: string, url: string) => {
    const safe = safeUrl(url.replace(/&amp;/g, "&"));
    return safe
      ? `<img class="md-image" src="${escapeHtml(safe)}" alt="${alt}" loading="lazy" />`
      : alt;
  });
  text = text.replace(/\[([^\]]+)\]\(([^)\s]+)\)/g, (_match, label: string, url: string) => {
    const safe = safeUrl(url.replace(/&amp;/g, "&"));
    return safe
      ? `<a href="#" data-open-url="${escapeHtml(safe)}">${label}</a>`
      : label;
  });
  text = text
    .replace(/\*\*([^*\n]+)\*\*/g, "<strong>$1</strong>")
    .replace(/__([^_\n]+)__/g, "<strong>$1</strong>")
    .replace(/~~([^~\n]+)~~/g, "<del>$1</del>")
    .replace(/(^|[^*])\*([^*\n]+)\*/g, "$1<em>$2</em>")
    .replace(/(^|[^_])_([^_\n]+)_/g, "$1<em>$2</em>");

  for (const name of [...mentionNames].sort((a, b) => b.length - a.length)) {
    if (!name.trim()) continue;
    const escaped = escapeHtml(name).replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    text = text.replace(
      new RegExp(`@${escaped}(?=$|[^\\p{L}\\p{N}_-])`, "giu"),
      `<span class="md-mention">@${escapeHtml(name)}</span>`
    );
  }

  return text.replace(/\u0000(\d+)\u0000/g, (_match, index: string) => codeSpans[Number(index)] || "");
}

function splitTableRow(line: string): string[] {
  return line
    .trim()
    .replace(/^\|/, "")
    .replace(/\|$/, "")
    .split("|")
    .map((cell) => cell.trim());
}

// Snapshot renders rebuild the room HTML often (streaming replies,
// quota ticks); parsing every bubble's markdown each time is wasted
// work for messages that did not change. Bounded FIFO cache.
const markdownCache = new Map<string, string>();
const MARKDOWN_CACHE_MAX = 300;

export function renderMarkdown(raw: string, mentionNames: string[] = []): string {
  const key = `${mentionNames.join("\u0001")}\u0002${raw}`;
  const hit = markdownCache.get(key);
  if (hit !== undefined) return hit;
  const html = renderMarkdownUncached(raw, mentionNames);
  if (markdownCache.size >= MARKDOWN_CACHE_MAX) {
    const oldest = markdownCache.keys().next().value;
    if (oldest !== undefined) markdownCache.delete(oldest);
  }
  markdownCache.set(key, html);
  return html;
}

function renderMarkdownUncached(raw: string, mentionNames: string[] = []): string {
  const lines = String(raw || "").replace(/\r\n?/g, "\n").split("\n");
  const out: string[] = [];
  let paragraph: string[] = [];
  let list: { ordered: boolean; items: string[] } | null = null;
  let quote: string[] = [];

  const flushParagraph = () => {
    if (!paragraph.length) return;
    out.push(`<p>${renderInline(paragraph.join("\n"), mentionNames).replace(/\n/g, "<br />")}</p>`);
    paragraph = [];
  };
  const flushList = () => {
    if (!list) return;
    const tag = list.ordered ? "ol" : "ul";
    out.push(`<${tag}>${list.items.map((item) => `<li>${item}</li>`).join("")}</${tag}>`);
    list = null;
  };
  const flushQuote = () => {
    if (!quote.length) return;
    out.push(
      `<blockquote>${renderInline(quote.join("\n"), mentionNames).replace(/\n/g, "<br />")}</blockquote>`
    );
    quote = [];
  };
  const flushAll = () => {
    flushParagraph();
    flushList();
    flushQuote();
  };

  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i];
    const trimmed = line.trim();

    const fence = trimmed.match(/^```([\w+-]*)\s*$/);
    if (fence) {
      flushAll();
      const code: string[] = [];
      i += 1;
      while (i < lines.length && !/^```\s*$/.test(lines[i].trim())) {
        code.push(lines[i]);
        i += 1;
      }
      const language = fence[1] || "code";
      out.push(
        `<div class="md-code"><div class="md-code-head"><span>${escapeHtml(language)}</span><button type="button" class="md-copy-code" data-copy-code="1" aria-label="Copy code">Copy</button></div><pre><code>${escapeHtml(code.join("\n"))}</code></pre></div>`
      );
      continue;
    }

    if (!trimmed) {
      flushAll();
      continue;
    }

    if (
      trimmed.includes("|") &&
      i + 1 < lines.length &&
      /^\|?[\s:|-]+\|?$/.test(lines[i + 1].trim()) &&
      lines[i + 1].includes("-")
    ) {
      flushAll();
      const headers = splitTableRow(trimmed);
      i += 2;
      const rows: string[][] = [];
      while (i < lines.length && lines[i].trim().includes("|")) {
        rows.push(splitTableRow(lines[i]));
        i += 1;
      }
      i -= 1;
      out.push(
        `<div class="md-table-wrap"><table><thead><tr>${headers
          .map((cell) => `<th>${renderInline(cell, mentionNames)}</th>`)
          .join("")}</tr></thead><tbody>${rows
          .map(
            (row) =>
              `<tr>${headers
                .map((_header, index) => `<td>${renderInline(row[index] || "", mentionNames)}</td>`)
                .join("")}</tr>`
          )
          .join("")}</tbody></table></div>`
      );
      continue;
    }

    const heading = trimmed.match(/^(#{1,6})\s+(.+)$/);
    if (heading) {
      flushAll();
      const level = Math.min(6, heading[1].length + 2);
      out.push(`<h${level}>${renderInline(heading[2], mentionNames)}</h${level}>`);
      continue;
    }

    if (/^(-{3,}|\*{3,}|_{3,})$/.test(trimmed)) {
      flushAll();
      out.push("<hr />");
      continue;
    }

    if (trimmed.startsWith(">")) {
      flushParagraph();
      flushList();
      quote.push(trimmed.replace(/^>\s?/, ""));
      continue;
    }
    flushQuote();

    const unordered = trimmed.match(/^[-*+]\s+(.+)$/);
    const ordered = trimmed.match(/^\d+[.)]\s+(.+)$/);
    if (unordered || ordered) {
      flushParagraph();
      const isOrdered = Boolean(ordered);
      if (!list || list.ordered !== isOrdered) {
        flushList();
        list = { ordered: isOrdered, items: [] };
      }
      let item = (unordered || ordered)![1];
      const task = item.match(/^\[( |x|X)\]\s+(.+)$/);
      if (task) {
        item = `<span class="md-task-check ${task[1].toLowerCase() === "x" ? "done" : ""}"></span>${renderInline(task[2], mentionNames)}`;
      } else {
        item = renderInline(item, mentionNames);
      }
      list.items.push(item);
      continue;
    }
    flushList();
    paragraph.push(line);
  }
  flushAll();
  return out.join("");
}
