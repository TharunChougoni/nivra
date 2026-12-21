#!/usr/bin/env node
// Zero-dependency static HTML documentation site builder for Nivra.
// Uses Node.js 22+ built-ins only. Works over file:// and GitHub Pages.

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(__dirname, "..");
const OUT_DIR = path.join(ROOT, "docs", "html");
const REPO_URL = "https://github.com/TharunChougoni/nivra/blob/main";

// Page registry grouped by application section.
const NAV_GROUPS = [
  {
    title: "Overview",
    items: [
      { src: "README.md", out: "index.html", label: "Home" },
      { src: "docs/README.md", out: "docs-index.html", label: "Doc Index" },
      { src: "docs/DIRECTION.md", out: "direction.html", label: "Direction" },
      { src: "CHANGELOG.md", out: "changelog.html", label: "Changelog" },
    ],
  },
  {
    title: "Architecture & Runtime",
    items: [
      { src: "docs/ARCHITECTURE.md", out: "architecture.html", label: "Architecture" },
      { src: "packaging/rust/CONFIGURATION.md", out: "configuration.html", label: "Configuration" },
      { src: "rust/README.md", out: "rust-workspace.html", label: "Rust Workspace" },
    ],
  },
  {
    title: "Trading & Data",
    items: [
      { src: "docs/STRATEGY.md", out: "strategy.html", label: "Strategy Contract" },
      { src: "docs/MARKET_DATA.md", out: "market-data.html", label: "Market Data & Archive" },
      { src: "docs/reference/NSE_FO_PAPER_COSTS.md", out: "nse-fo-paper-costs.html", label: "NSE F&O Paper Costs" },
      { src: "strategies/README.md", out: "strategies.html", label: "Strategy Seeds" },
      { src: "strategies/BENCHMARK.md", out: "benchmarks.html", label: "Strategy Benchmarks" },
    ],
  },
  {
    title: "Research & Agents",
    items: [
      { src: "docs/RESEARCH.md", out: "research.html", label: "Research Loop" },
      { src: "docs/RESEARCH_TOOLS.md", out: "research-tools.html", label: "Tool Examples" },
      { src: "docs/AGENT.md", out: "agent.html", label: "Model Lanes" },
      { src: "verification/research/README.md", out: "verification.html", label: "TLA+ Verification" },
    ],
  },
  {
    title: "Dashboard",
    items: [
      { src: "docs/DASHBOARD.md", out: "dashboard.html", label: "Dashboard" },
    ],
  },
  {
    title: "Operations & Dev",
    items: [
      { src: "docs/OPERATIONS.md", out: "operations.html", label: "Operations" },
      { src: "docs/DEVELOPMENT.md", out: "development.html", label: "Development & Releases" },
      { src: "docs/TESTING.md", out: "testing.html", label: "Testing" },
      { src: "fixtures/README.md", out: "fixtures.html", label: "Fixtures" },
    ],
  },
];

const PAGES = NAV_GROUPS.flatMap((g) => g.items.map((item) => ({ ...item, group: g.title })));
const SRC_TO_OUT = new Map(PAGES.map((p) => [p.src, p.out]));

function escapeHtml(text) {
  return String(text)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

function slugify(text) {
  return String(text)
    .toLowerCase()
    .replace(/`([^`]+)`/g, "$1")
    .replace(/\[([^\]]+)\]\([^)]+\)/g, "$1")
    .replace(/[^a-z0-9\s-]/g, "")
    .trim()
    .replace(/\s+/g, "-")
    .replace(/-+/g, "-");
}

function stripMarkdown(md) {
  return md
    .replace(/```[\s\S]*?```/g, " ")
    .replace(/`([^`]+)`/g, "$1")
    .replace(/!\[([^\]]*)\]\([^)]+\)/g, "$1")
    .replace(/\[([^\]]+)\]\([^)]+\)/g, "$1")
    .replace(/[#>*_~|]+/g, " ")
    .replace(/\s+/g, " ")
    .trim();
}

function resolveLink(rawHref, sourceRelPath) {
  const href = rawHref.trim();
  if (
    !href ||
    href.startsWith("#") ||
    href.startsWith("http://") ||
    href.startsWith("https://") ||
    href.startsWith("mailto:")
  ) {
    return { href, external: /^https?:\/\//.test(href) };
  }

  const hashIdx = href.indexOf("#");
  const filePart = hashIdx >= 0 ? href.slice(0, hashIdx) : href;
  const hashPart = hashIdx >= 0 ? href.slice(hashIdx) : "";
  if (!filePart) return { href: hashPart, external: false };

  const sourceDir = path.posix.dirname(sourceRelPath);
  const repoRel = path.posix.normalize(path.posix.join(sourceDir, filePart));

  if (repoRel === "docs/html/index.html") {
    return { href: `index.html${hashPart}`, external: false };
  }
  if (repoRel.startsWith("docs/html/")) {
    return { href: `${repoRel.slice("docs/html/".length)}${hashPart}`, external: false };
  }
  if (SRC_TO_OUT.has(repoRel)) {
    return { href: `${SRC_TO_OUT.get(repoRel)}${hashPart}`, external: false };
  }
  if (repoRel.startsWith("docs/assets/")) {
    return { href: `assets/${repoRel.slice("docs/assets/".length)}${hashPart}`, external: false };
  }

  // Non-doc repository files point to GitHub so local HTML links never break.
  const cleanRel = repoRel.replace(/^\.\//, "");
  return { href: `${REPO_URL}/${cleanRel}${hashPart}`, external: true };
}

function renderInline(text, sourceRelPath) {
  const tokens = [];
  const stash = (html) => {
    const id = `\u0000${tokens.length}\u0000`;
    tokens.push(html);
    return id;
  };

  // Code spans first so markdown syntax inside backticks is untouched.
  let out = text.replace(/`([^`]+)`/g, (_, code) => stash(`<code>${escapeHtml(code)}</code>`));

  // Images
  out = out.replace(/!\[([^\]]*)\]\(([^)\s]+)\)/g, (_, alt, src) => {
    const resolved = resolveLink(src, sourceRelPath);
    return stash(`<img src="${escapeHtml(resolved.href)}" alt="${escapeHtml(alt)}" loading="lazy">`);
  });

  // Links
  out = out.replace(/\[([^\]]+)\]\(([^)\s]+)\)/g, (_, label, href) => {
    const resolved = resolveLink(href, sourceRelPath);
    const attrs = resolved.external ? ' target="_blank" rel="noopener noreferrer"' : "";
    const inner = renderInline(label, sourceRelPath);
    return stash(`<a href="${escapeHtml(resolved.href)}"${attrs}>${inner}</a>`);
  });

  out = escapeHtml(out);
  out = out.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
  out = out.replace(/\*([^*\n]+)\*/g, "<em>$1</em>");
  out = out.replace(/~~([^~]+)~~/g, "<del>$1</del>");

  // Restore stashed tokens (support nested inline links inside stash)
  for (let pass = 0; pass < 3; pass++) {
    out = out.replace(/\u0000(\d+)\u0000/g, (_, idx) => tokens[Number(idx)] ?? "");
  }
  return out;
}

function isTableSeparator(line) {
  return /^\s*\|?(?:\s*:?-+:?\s*\|)+\s*:?-+:?\s*\|?\s*$/.test(line);
}

function parseTableRow(line) {
  let trimmed = line.trim();
  if (trimmed.startsWith("|")) trimmed = trimmed.slice(1);
  if (trimmed.endsWith("|")) trimmed = trimmed.slice(0, -1);
  // Split on unescaped pipes outside backticks.
  const cells = [];
  let cur = "";
  let inCode = false;
  for (let i = 0; i < trimmed.length; i++) {
    const ch = trimmed[i];
    if (ch === "`") {
      inCode = !inCode;
      cur += ch;
    } else if (ch === "\\" && trimmed[i + 1] === "|") {
      cur += "|";
      i++;
    } else if (ch === "|" && !inCode) {
      cells.push(cur.trim());
      cur = "";
    } else {
      cur += ch;
    }
  }
  cells.push(cur.trim());
  return cells;
}

function renderMarkdown(md, sourceRelPath) {
  const lines = md.replace(/\r\n/g, "\n").split("\n");
  const blocks = [];
  const toc = [];
  const usedIds = new Map();
  let title = null;
  let i = 0;

  const uniqueId = (raw) => {
    const base = slugify(raw) || "section";
    const count = usedIds.get(base) || 0;
    usedIds.set(base, count + 1);
    return count === 0 ? base : `${base}-${count}`;
  };

  while (i < lines.length) {
    const line = lines[i];

    // Blank line
    if (!line.trim()) {
      i++;
      continue;
    }

    // Fenced code block
    const fence = line.match(/^```([a-zA-Z0-9_-]*)\s*$/);
    if (fence) {
      const lang = fence[1] || "";
      const codeLines = [];
      i++;
      while (i < lines.length && !/^```\s*$/.test(lines[i])) {
        codeLines.push(lines[i]);
        i++;
      }
      i++; // skip closing fence
      const langLabel = lang ? `<span class="code-lang">${escapeHtml(lang)}</span>` : "";
      const langClass = lang ? ` class="language-${escapeHtml(lang)}"` : "";
      blocks.push(
        `<div class="code-block"><div class="code-header">${langLabel}<button type="button" class="copy-btn" aria-label="Copy code">Copy</button></div><pre><code${langClass}>${escapeHtml(codeLines.join("\n"))}</code></pre></div>`
      );
      continue;
    }

    // Heading
    const heading = line.match(/^(#{1,6})\s+(.*)$/);
    if (heading) {
      const level = heading[1].length;
      const rawText = heading[2].trim();
      const id = uniqueId(rawText);
      const plain = stripMarkdown(rawText);
      if (level === 1 && !title) title = plain;
      if (level >= 2 && level <= 3) toc.push({ level, id, text: plain });
      blocks.push(
        `<h${level} id="${id}">${renderInline(rawText, sourceRelPath)} <a class="anchor-link" href="#${id}" aria-label="Link to ${escapeHtml(plain)}">#</a></h${level}>`
      );
      i++;
      continue;
    }

    // Horizontal rule
    if (/^\s*([-*_])\s*\1\s*\1[\s\1]*$/.test(line)) {
      blocks.push("<hr>");
      i++;
      continue;
    }

    // Blockquote
    if (/^\s*>\s?/.test(line)) {
      const qLines = [];
      while (i < lines.length && /^\s*>\s?/.test(lines[i])) {
        qLines.push(lines[i].replace(/^\s*>\s?/, ""));
        i++;
      }
      const inner = renderMarkdown(qLines.join("\n"), sourceRelPath).html;
      blocks.push(`<blockquote>${inner}</blockquote>`);
      continue;
    }

    // Table
    if (line.includes("|") && i + 1 < lines.length && isTableSeparator(lines[i + 1])) {
      const headers = parseTableRow(line);
      const aligns = parseTableRow(lines[i + 1]).map((sep) => {
        if (sep.startsWith(":") && sep.endsWith(":")) return "center";
        if (sep.endsWith(":")) return "right";
        return "left";
      });
      i += 2;
      const rows = [];
      while (i < lines.length && lines[i].trim() && lines[i].includes("|")) {
        rows.push(parseTableRow(lines[i]));
        i++;
      }
      const th = headers
        .map((c, idx) => `<th style="text-align:${aligns[idx] || "left"}">${renderInline(c, sourceRelPath)}</th>`)
        .join("");
      const trs = rows
        .map((row) => {
          const tds = headers
            .map((_, idx) => `<td style="text-align:${aligns[idx] || "left"}">${renderInline(row[idx] || "", sourceRelPath)}</td>`)
            .join("");
          return `<tr>${tds}</tr>`;
        })
        .join("");
      blocks.push(`<div class="table-wrap"><table><thead><tr>${th}</tr></thead><tbody>${trs}</tbody></table></div>`);
      continue;
    }

    // Unordered or ordered list
    const ulMatch = line.match(/^(\s*)[-*+]\s+(.*)$/);
    const olMatch = line.match(/^(\s*)\d+\.\s+(.*)$/);
    if (ulMatch || olMatch) {
      const ordered = Boolean(olMatch);
      const tag = ordered ? "ol" : "ul";
      const items = [];
      while (i < lines.length) {
        const cur = lines[i];
        const m = ordered ? cur.match(/^\s*\d+\.\s+(.*)$/) : cur.match(/^\s*[-*+]\s+(.*)$/);
        if (m) {
          items.push([m[1]]);
          i++;
        } else if (cur.trim() && /^\s{2,}\S/.test(cur) && items.length > 0 && !cur.match(/^\s*```/)) {
          items[items.length - 1].push(cur.trim());
          i++;
        } else {
          break;
        }
      }
      const lis = items.map((parts) => `<li>${renderInline(parts.join(" "), sourceRelPath)}</li>`).join("");
      blocks.push(`<${tag}>${lis}</${tag}>`);
      continue;
    }

    // Paragraph
    const pLines = [];
    while (i < lines.length && lines[i].trim()) {
      const cur = lines[i];
      if (
        /^```/.test(cur) ||
        /^#{1,6}\s+/.test(cur) ||
        /^\s*>\s?/.test(cur) ||
        /^\s*[-*+]\s+/.test(cur) ||
        /^\s*\d+\.\s+/.test(cur) ||
        (cur.includes("|") && i + 1 < lines.length && isTableSeparator(lines[i + 1]))
      ) {
        break;
      }
      pLines.push(cur.trim());
      i++;
    }
    blocks.push(`<p>${renderInline(pLines.join(" "), sourceRelPath)}</p>`);
  }

  return { title, html: blocks.join("\n"), toc };
}

const CSS = `
@font-face {
  font-family: "Inter";
  font-style: normal;
  font-weight: 100 900;
  font-display: swap;
  src: url("assets/inter.woff2") format("woff2-variations");
}

/* Matches Nivra dashboard v2 semantic tokens (rust/nivra-web/src/web/v2/src/styles/app.css). */
:root {
  color-scheme: dark;
  --c-bg: oklch(0.18 0.006 75);
  --c-surface: oklch(0.208 0.006 75);
  --c-raised: oklch(0.236 0.007 75);
  --c-overlay: oklch(0.262 0.007 75);
  --c-line-subtle: oklch(0.268 0.007 75);
  --c-line: oklch(0.312 0.008 75);
  --c-line-strong: oklch(0.4 0.009 75);
  --c-text: oklch(0.905 0.008 75);
  --c-text-2: oklch(0.765 0.01 75);
  --c-text-3: oklch(0.665 0.01 75);
  --c-text-4: oklch(0.54 0.01 75);
  --c-accent: oklch(0.735 0.06 245);
  --c-accent-soft: oklch(0.29 0.028 245);
  --c-accent-line: oklch(0.47 0.045 245);
  --c-gain: oklch(0.745 0.068 148);
  --c-gain-soft: oklch(0.275 0.026 148);
  --c-loss: oklch(0.715 0.072 32);
  --c-warn: oklch(0.79 0.072 82);
  --c-scrim: oklch(0.12 0.006 75 / 0.5);
  --c-vignette: oklch(0.205 0.008 75);
  --shadow-pop: 0 8px 24px oklch(0.08 0 0 / 0.35);

  --radius-chip: 4px;
  --radius-control: 6px;
  --radius-panel: 10px;
  --ease-out: cubic-bezier(0.22, 1, 0.36, 1);

  --sidebar-w: 248px;
  --toc-w: 224px;
  --topbar-h: 52px;
  --font-sans: "Inter", ui-sans-serif, system-ui, -apple-system, "Segoe UI", sans-serif;
  --font-mono: ui-monospace, "SF Mono", "JetBrains Mono", Menlo, Consolas, monospace;
}

:root[data-theme="light"] {
  color-scheme: light;
  --c-bg: oklch(0.965 0.005 75);
  --c-surface: oklch(0.988 0.004 75);
  --c-raised: oklch(0.945 0.006 75);
  --c-overlay: oklch(0.995 0.003 75);
  --c-line-subtle: oklch(0.915 0.007 75);
  --c-line: oklch(0.87 0.008 75);
  --c-line-strong: oklch(0.76 0.01 75);
  --c-text: oklch(0.255 0.01 75);
  --c-text-2: oklch(0.4 0.01 75);
  --c-text-3: oklch(0.49 0.01 75);
  --c-text-4: oklch(0.6 0.01 75);
  --c-accent: oklch(0.5 0.07 245);
  --c-accent-soft: oklch(0.92 0.022 245);
  --c-accent-line: oklch(0.7 0.045 245);
  --c-gain: oklch(0.495 0.075 148);
  --c-gain-soft: oklch(0.925 0.025 148);
  --c-loss: oklch(0.505 0.09 32);
  --c-warn: oklch(0.52 0.08 75);
  --c-scrim: oklch(0.3 0.01 75 / 0.28);
  --c-vignette: oklch(0.985 0.004 75);
  --shadow-pop: 0 8px 24px oklch(0.3 0.01 75 / 0.12);
}

*, *::before, *::after { box-sizing: border-box; }
html {
  background: var(--c-bg);
  color: var(--c-text);
  font-family: var(--font-sans);
  font-size: 14px;
  line-height: 1.6;
  font-feature-settings: "cv11" 1, "ss01" 1;
  -webkit-font-smoothing: antialiased;
  text-rendering: optimizeLegibility;
  scroll-behavior: smooth;
  scroll-padding-top: calc(var(--topbar-h) + 20px);
}
body {
  margin: 0;
  min-height: 100dvh;
  background:
    radial-gradient(120% 60% at 50% -10%, var(--c-vignette) 0%, transparent 60%),
    var(--c-bg);
  background-attachment: fixed;
}
::selection { background: var(--c-accent-soft); color: var(--c-text); }
:focus-visible { outline: 2px solid var(--c-accent-line); outline-offset: 2px; border-radius: 4px; }
* { scrollbar-width: thin; scrollbar-color: var(--c-line) transparent; }
button, input { font: inherit; color: inherit; }

/* Top status bar — mirrors dashboard AppShell header */
.topbar {
  position: fixed;
  top: 0; left: var(--sidebar-w); right: 0;
  height: var(--topbar-h);
  z-index: 40;
  display: flex;
  align-items: center;
  gap: 10px;
  padding: 0 20px;
  background: var(--c-surface);
  border-bottom: 1px solid var(--c-line-subtle);
}

.menu-btn {
  display: none;
  height: 32px;
  background: var(--c-raised);
  border: 1px solid var(--c-line);
  color: var(--c-text-2);
  border-radius: var(--radius-control);
  padding: 0 10px;
  cursor: pointer;
  font-size: 13px;
  transition: color 120ms var(--ease-out), border-color 120ms var(--ease-out);
}
.menu-btn:hover { color: var(--c-text); border-color: var(--c-line-strong); }

.mobile-brand { display: none; text-decoration: none; }

.status-pills {
  display: flex;
  align-items: center;
  gap: 8px;
}
.status-chip {
  display: inline-flex;
  align-items: center;
  gap: 6px;
  height: 26px;
  padding: 0 9px;
  border-radius: var(--radius-chip);
  border: 1px solid var(--c-line);
  background: var(--c-raised);
  color: var(--c-text-2);
  font-size: 12px;
  font-weight: 500;
  white-space: nowrap;
}
.status-chip.gain {
  border-color: transparent;
  background: var(--c-gain-soft);
  color: var(--c-gain);
}
.status-dot {
  width: 6px;
  height: 6px;
  border-radius: 999px;
  background: var(--c-gain);
}

.search-wrap {
  position: relative;
  width: 280px;
  max-width: 100%;
  margin-left: auto;
}
.search-box {
  display: flex;
  align-items: center;
  gap: 8px;
  height: 32px;
  padding: 0 10px;
  border-radius: var(--radius-control);
  border: 1px solid var(--c-line);
  background: var(--c-raised);
  transition: border-color 120ms var(--ease-out);
}
.search-box:focus-within { border-color: var(--c-accent-line); }
#search-input {
  width: 100%;
  min-width: 0;
  border: 0;
  background: transparent;
  color: var(--c-text);
  font-size: 13px;
  outline: none;
}
#search-input::placeholder { color: var(--c-text-4); }
.kbd {
  flex-shrink: 0;
  font-family: var(--font-mono);
  font-size: 11px;
  line-height: 1;
  color: var(--c-text-3);
  border: 1px solid var(--c-line);
  border-radius: var(--radius-chip);
  padding: 3px 5px;
  background: var(--c-surface);
}
.search-results {
  position: absolute;
  top: 38px;
  left: 0;
  right: 0;
  background: var(--c-overlay);
  border: 1px solid var(--c-line-strong);
  border-radius: var(--radius-panel);
  box-shadow: var(--shadow-pop);
  max-height: 380px;
  overflow-y: auto;
  display: none;
  z-index: 60;
}
.search-results.open { display: block; }
.search-item {
  display: block;
  padding: 9px 12px;
  text-decoration: none;
  color: var(--c-text);
  border-bottom: 1px solid var(--c-line-subtle);
  transition: background-color 120ms var(--ease-out);
}
.search-item:last-child { border-bottom: 0; }
.search-item:hover { background: var(--c-raised); text-decoration: none; }
.search-title { font-size: 13px; font-weight: 500; color: var(--c-text); }
.search-group {
  display: inline-block;
  font-size: 11px;
  color: var(--c-accent);
  background: var(--c-accent-soft);
  border-radius: var(--radius-chip);
  padding: 1px 6px;
  margin-left: 8px;
  font-weight: 500;
}
.search-snippet { font-size: 12px; color: var(--c-text-3); margin-top: 2px; line-height: 1.45; }
.search-empty { padding: 12px; font-size: 13px; color: var(--c-text-3); }

.theme-btn {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  border: 1px solid var(--c-line);
  background: var(--c-raised);
  color: var(--c-text-2);
  border-radius: var(--radius-control);
  height: 32px;
  padding: 0 10px;
  font-size: 12px;
  font-weight: 500;
  cursor: pointer;
  white-space: nowrap;
  transition: color 120ms var(--ease-out), border-color 120ms var(--ease-out), background-color 120ms var(--ease-out);
}
.theme-btn:hover { color: var(--c-text); border-color: var(--c-line-strong); }

.layout {
  display: flex;
  padding-top: var(--topbar-h);
  min-height: 100dvh;
}

/* Sidebar — mirrors dashboard Sidebar.tsx */
.sidebar {
  position: fixed;
  top: 0;
  bottom: 0;
  left: 0;
  width: var(--sidebar-w);
  overflow-y: auto;
  padding: 16px 12px 28px;
  background: var(--c-surface);
  border-right: 1px solid var(--c-line-subtle);
  z-index: 45;
}
.brand-block {
  display: flex;
  flex-direction: column;
  gap: 5px;
  padding: 2px 10px 18px;
  margin-bottom: 8px;
  text-decoration: none;
}
.brand-block:hover { text-decoration: none; }
.wordmark {
  display: inline-flex;
  align-items: baseline;
  font-size: 20px;
  line-height: 1;
  font-weight: 600;
  letter-spacing: -0.035em;
  color: var(--c-text);
  user-select: none;
}
.wordmark-dot {
  margin-left: 0.06em;
  display: inline-block;
  width: 0.22em;
  height: 0.22em;
  transform: translateY(-0.02em);
  border-radius: 1px;
  background: var(--c-gain);
}
.brand-sub {
  font-size: 12px;
  line-height: 16px;
  font-weight: 500;
  letter-spacing: 0.04em;
  color: var(--c-text-3);
}

.nav-group { margin-bottom: 18px; }
.nav-group-title {
  font-size: 12px;
  line-height: 16px;
  font-weight: 500;
  letter-spacing: 0.04em;
  color: var(--c-text-3);
  padding: 0 10px 6px;
}
.nav-link {
  display: flex;
  align-items: center;
  height: 34px;
  padding: 0 10px;
  border-radius: var(--radius-control);
  border: 1px solid transparent;
  font-size: 13.5px;
  color: var(--c-text-2);
  text-decoration: none;
  margin-bottom: 2px;
  transition: background-color 120ms var(--ease-out), color 120ms var(--ease-out), border-color 120ms var(--ease-out);
}
.nav-link:hover { background: var(--c-raised); color: var(--c-text); text-decoration: none; }
.nav-link.active {
  background: var(--c-accent-soft);
  border-color: color-mix(in oklch, var(--c-accent-line) 50%, transparent);
  color: var(--c-text);
  font-weight: 500;
}

.main-wrap {
  flex: 1;
  margin-left: var(--sidebar-w);
  margin-right: var(--toc-w);
  min-width: 0;
}
.content {
  max-width: 840px;
  margin: 0 auto;
  padding: 28px 36px 64px;
}

.toc {
  position: fixed;
  top: var(--topbar-h);
  right: 0;
  width: var(--toc-w);
  max-height: calc(100dvh - var(--topbar-h));
  overflow-y: auto;
  padding: 24px 16px;
}
.toc-title {
  font-size: 12px;
  line-height: 16px;
  font-weight: 500;
  letter-spacing: 0.04em;
  color: var(--c-text-3);
  margin-bottom: 10px;
}
.toc a {
  display: block;
  font-size: 12.5px;
  line-height: 1.45;
  color: var(--c-text-3);
  text-decoration: none;
  padding: 4px 0 4px 10px;
  border-left: 1px solid var(--c-line-subtle);
  transition: color 120ms var(--ease-out), border-color 120ms var(--ease-out);
}
.toc a.lvl-3 { padding-left: 18px; font-size: 12px; }
.toc a:hover { color: var(--c-text); text-decoration: none; }
.toc a.active { color: var(--c-accent); border-left-color: var(--c-accent); }

.eyebrow {
  font-size: 12px;
  line-height: 16px;
  font-weight: 500;
  letter-spacing: 0.04em;
  color: var(--c-text-3);
  margin-bottom: 4px;
}

h1, h2, h3, h4 {
  color: var(--c-text);
  letter-spacing: -0.015em;
  line-height: 1.3;
  font-weight: 600;
}
h1 { font-size: 24px; line-height: 32px; margin: 0 0 16px; }
h2 {
  font-size: 16px;
  line-height: 24px;
  margin: 28px 0 10px;
  padding-top: 16px;
  border-top: 1px solid var(--c-line-subtle);
}
h3 { font-size: 14.5px; line-height: 22px; margin: 20px 0 8px; }
h4 { font-size: 13.5px; line-height: 20px; margin: 16px 0 6px; }

.anchor-link {
  opacity: 0;
  color: var(--c-text-4);
  text-decoration: none;
  font-weight: 400;
  margin-left: 6px;
  font-size: 0.9em;
  transition: opacity 120ms var(--ease-out);
}
h1:hover .anchor-link, h2:hover .anchor-link, h3:hover .anchor-link { opacity: 1; }

p { margin: 0 0 12px; color: var(--c-text-2); }
a { color: var(--c-accent); text-decoration: none; text-underline-offset: 2px; }
a:hover { text-decoration: underline; }
strong { color: var(--c-text); font-weight: 500; }
ul, ol { margin: 0 0 14px; padding-left: 20px; color: var(--c-text-2); }
li { margin-bottom: 5px; }
hr { border: 0; border-top: 1px solid var(--c-line-subtle); margin: 24px 0; }
img {
  max-width: 100%;
  height: auto;
  border-radius: var(--radius-panel);
  border: 1px solid var(--c-line);
  margin: 14px 0;
  background: var(--c-surface);
  padding: 12px;
}

blockquote {
  margin: 14px 0;
  padding: 12px 16px;
  border: 1px solid var(--c-line);
  border-left: 2px solid var(--c-accent);
  background: var(--c-surface);
  border-radius: var(--radius-panel);
}
blockquote p:last-child { margin-bottom: 0; }

code {
  font-family: var(--font-mono);
  font-size: 12.5px;
  font-variant-numeric: tabular-nums;
  background: var(--c-raised);
  color: var(--c-text);
  padding: 1.5px 5px;
  border-radius: var(--radius-chip);
  border: 1px solid var(--c-line-subtle);
}

.code-block {
  margin: 14px 0 18px;
  border: 1px solid var(--c-line);
  border-radius: var(--radius-panel);
  background: var(--c-surface);
  overflow: hidden;
}
.code-header {
  display: flex;
  justify-content: space-between;
  align-items: center;
  min-height: 34px;
  padding: 4px 12px;
  background: var(--c-raised);
  border-bottom: 1px solid var(--c-line-subtle);
  font-size: 12px;
  color: var(--c-text-3);
}
.code-lang { font-family: var(--font-mono); text-transform: lowercase; }
.copy-btn {
  background: var(--c-surface);
  color: var(--c-text-2);
  border: 1px solid var(--c-line);
  border-radius: var(--radius-chip);
  padding: 2px 8px;
  font-size: 11.5px;
  cursor: pointer;
  transition: color 120ms var(--ease-out), border-color 120ms var(--ease-out);
}
.copy-btn:hover { color: var(--c-text); border-color: var(--c-line-strong); }
.code-block pre {
  margin: 0;
  padding: 12px 14px;
  overflow-x: auto;
  font-size: 12.5px;
  line-height: 1.55;
  background: var(--c-bg);
}
.code-block pre code {
  background: transparent;
  border: 0;
  padding: 0;
  font-size: inherit;
}

/* Tables — mirrors dashboard Table.tsx */
.table-wrap {
  margin: 14px 0 18px;
  overflow-x: auto;
  border: 1px solid var(--c-line);
  border-radius: var(--radius-panel);
  background: var(--c-surface);
}
table {
  width: 100%;
  border-collapse: collapse;
  font-size: 13px;
  font-variant-numeric: tabular-nums;
}
th, td {
  padding: 9px 14px;
  border-bottom: 1px solid var(--c-line-subtle);
  vertical-align: top;
}
th {
  background: var(--c-surface);
  color: var(--c-text-3);
  font-size: 12px;
  font-weight: 500;
  letter-spacing: 0.02em;
  white-space: nowrap;
  border-bottom: 1px solid var(--c-line);
}
tbody tr { transition: background-color 120ms var(--ease-out); }
tbody tr:hover { background: var(--c-raised); }
tr:last-child td { border-bottom: 0; }

.pager {
  display: flex;
  justify-content: space-between;
  gap: 12px;
  margin-top: 36px;
  padding-top: 18px;
  border-top: 1px solid var(--c-line-subtle);
}
.pager a {
  display: block;
  flex: 1;
  max-width: 280px;
  padding: 10px 14px;
  border: 1px solid var(--c-line);
  border-radius: var(--radius-panel);
  background: var(--c-surface);
  text-decoration: none;
  color: var(--c-text);
  transition: border-color 120ms var(--ease-out), background-color 120ms var(--ease-out);
}
.pager a:hover { border-color: var(--c-line-strong); background: var(--c-raised); text-decoration: none; }
.pager a.next { margin-left: auto; text-align: right; }
.pager-label { font-size: 12px; color: var(--c-text-3); letter-spacing: 0.03em; }
.pager-title { font-size: 13.5px; font-weight: 500; margin-top: 2px; color: var(--c-text); }

.site-footer {
  margin-top: 28px;
  font-size: 12px;
  color: var(--c-text-3);
}

.backdrop {
  display: none;
  position: fixed;
  inset: 0;
  background: var(--c-scrim);
  z-index: 42;
}

@media (max-width: 1180px) {
  .main-wrap { margin-right: 0; }
  .toc { display: none; }
}
@media (max-width: 860px) {
  .topbar { left: 0; padding: 0 14px; }
  .menu-btn { display: inline-flex; align-items: center; }
  .mobile-brand { display: inline-flex; }
  .status-pills { display: none; }
  .sidebar { transform: translateX(-100%); transition: transform 180ms var(--ease-out); }
  .sidebar.open { transform: translateX(0); box-shadow: var(--shadow-pop); }
  .backdrop.open { display: block; }
  .main-wrap { margin-left: 0; }
  .content { padding: 22px 16px 48px; }
}
`;

const APP_JS = `
(function () {
  var root = document.documentElement;
  var saved = null;
  try { saved = localStorage.getItem("nivra-docs-theme"); } catch (e) {}
  if (saved === "light" || saved === "dark") root.setAttribute("data-theme", saved);

  var themeBtn = document.getElementById("theme-toggle");
  function syncThemeLabel() {
    if (!themeBtn) return;
    themeBtn.textContent = root.getAttribute("data-theme") === "light" ? "Dark" : "Light";
  }
  syncThemeLabel();
  if (themeBtn) {
    themeBtn.addEventListener("click", function () {
      var next = root.getAttribute("data-theme") === "light" ? "dark" : "light";
      root.setAttribute("data-theme", next);
      try { localStorage.setItem("nivra-docs-theme", next); } catch (e) {}
      syncThemeLabel();
    });
  }

  var menuBtn = document.getElementById("menu-btn");
  var sidebar = document.getElementById("sidebar");
  var backdrop = document.getElementById("backdrop");
  function closeDrawer() {
    if (sidebar) sidebar.classList.remove("open");
    if (backdrop) backdrop.classList.remove("open");
  }
  if (menuBtn && sidebar && backdrop) {
    menuBtn.addEventListener("click", function () {
      sidebar.classList.toggle("open");
      backdrop.classList.toggle("open");
    });
    backdrop.addEventListener("click", closeDrawer);
  }

  // Copy buttons
  document.querySelectorAll(".copy-btn").forEach(function (btn) {
    btn.addEventListener("click", function () {
      var code = btn.closest(".code-block").querySelector("code");
      if (!code) return;
      var text = code.textContent || "";
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(function () {
          btn.textContent = "Copied";
          setTimeout(function () { btn.textContent = "Copy"; }, 1200);
        });
      }
    });
  });

  // Client-side full-text search (reads global window.NIVRA_SEARCH_INDEX)
  var input = document.getElementById("search-input");
  var results = document.getElementById("search-results");
  var index = window.NIVRA_SEARCH_INDEX || [];
  function esc(s) {
    return String(s).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
  }
  function renderSearch(q) {
    var query = q.trim().toLowerCase();
    if (!query) {
      results.classList.remove("open");
      results.innerHTML = "";
      return;
    }
    var terms = query.split(/\\s+/).filter(Boolean);
    var hits = [];
    for (var i = 0; i < index.length; i++) {
      var doc = index[i];
      var hay = (doc.title + " " + doc.group + " " + doc.text).toLowerCase();
      var ok = true;
      for (var t = 0; t < terms.length; t++) {
        if (hay.indexOf(terms[t]) === -1) { ok = false; break; }
      }
      if (!ok) continue;
      var score = doc.title.toLowerCase().indexOf(query) >= 0 ? 10 : 1;
      var pos = doc.text.toLowerCase().indexOf(terms[0]);
      var start = Math.max(0, pos - 40);
      var snippet = doc.text.slice(start, start + 140);
      hits.push({ doc: doc, score: score, snippet: snippet });
    }
    hits.sort(function (a, b) { return b.score - a.score; });
    hits = hits.slice(0, 12);
    if (!hits.length) {
      results.innerHTML = '<div class="search-empty">No matching pages found.</div>';
    } else {
      results.innerHTML = hits.map(function (h) {
        return '<a class="search-item" href="' + esc(h.doc.out) + '">' +
          '<div class="search-title">' + esc(h.doc.title) +
          '<span class="search-group">' + esc(h.doc.group) + '</span></div>' +
          '<div class="search-snippet">' + esc(h.snippet) + '...</div></a>';
      }).join("");
    }
    results.classList.add("open");
  }
  if (input && results) {
    input.addEventListener("input", function () { renderSearch(input.value); });
    document.addEventListener("keydown", function (e) {
      if (
        (e.key === "/" && document.activeElement !== input && document.activeElement.tagName !== "INPUT") ||
        ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k")
      ) {
        e.preventDefault();
        input.focus();
      } else if (e.key === "Escape") {
        results.classList.remove("open");
        input.blur();
      }
    });
    document.addEventListener("click", function (e) {
      if (!e.target.closest(".search-wrap")) results.classList.remove("open");
    });
  }

  // Highlight active heading in TOC
  var tocLinks = Array.prototype.slice.call(document.querySelectorAll(".toc a"));
  if (tocLinks.length && "IntersectionObserver" in window) {
    var byId = {};
    tocLinks.forEach(function (a) { byId[a.getAttribute("href").slice(1)] = a; });
    var obs = new IntersectionObserver(function (entries) {
      entries.forEach(function (entry) {
        if (entry.isIntersecting && byId[entry.target.id]) {
          tocLinks.forEach(function (a) { a.classList.remove("active"); });
          byId[entry.target.id].classList.add("active");
        }
      });
    }, { rootMargin: "-70px 0px -70% 0px" });
    document.querySelectorAll("h2[id], h3[id]").forEach(function (h) { obs.observe(h); });
  }
})();
`;

function renderSidebar(activeOut) {
  return NAV_GROUPS.map((g) => {
    const links = g.items
      .map(
        (item) =>
          `<a class="nav-link${item.out === activeOut ? " active" : ""}" href="${escapeHtml(item.out)}">${escapeHtml(item.label)}</a>`
      )
      .join("\n");
    return `<div class="nav-group"><div class="nav-group-title">${escapeHtml(g.title)}</div>\n${links}\n</div>`;
  }).join("\n");
}

function renderToc(toc) {
  if (!toc.length) return "";
  const items = toc
    .map((h) => `<a class="lvl-${h.level}" href="#${escapeHtml(h.id)}">${escapeHtml(h.text)}</a>`)
    .join("\n");
  return `<aside class="toc" aria-label="On this page"><div class="toc-title">On this page</div>\n${items}\n</aside>`;
}

function renderPage(page, idx, rendered) {
  const prev = idx > 0 ? PAGES[idx - 1] : null;
  const next = idx < PAGES.length - 1 ? PAGES[idx + 1] : null;
  const pager = `<nav class="pager" aria-label="Page navigation">
  ${prev ? `<a class="prev" href="${escapeHtml(prev.out)}"><div class="pager-label">Previous</div><div class="pager-title">${escapeHtml(prev.label)}</div></a>` : "<span></span>"}
  ${next ? `<a class="next" href="${escapeHtml(next.out)}"><div class="pager-label">Next</div><div class="pager-title">${escapeHtml(next.label)}</div></a>` : ""}
</nav>`;

  const docTitle = rendered.title || page.label;
  return `<!doctype html>
<html lang="en" data-theme="dark">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>${escapeHtml(docTitle)} — Nivra Docs</title>
  <link rel="stylesheet" href="style.css">
</head>
<body>
  <header class="topbar">
    <button type="button" id="menu-btn" class="menu-btn" aria-label="Toggle navigation">Menu</button>
    <a class="mobile-brand" href="index.html" aria-label="Nivra documentation">
      <span class="wordmark">nivra<span class="wordmark-dot" aria-hidden="true"></span></span>
    </a>
    <div class="status-pills">
      <span class="status-chip gain"><span class="status-dot" aria-hidden="true"></span>ASD-STE100</span>
      <span class="status-chip">Paper only</span>
    </div>
    <div class="search-wrap">
      <div class="search-box">
        <input id="search-input" type="search" placeholder="Search docs" autocomplete="off" aria-label="Search documentation">
        <span class="kbd" aria-hidden="true">Ctrl K</span>
      </div>
      <div id="search-results" class="search-results" role="listbox"></div>
    </div>
    <button type="button" id="theme-toggle" class="theme-btn" aria-label="Toggle color theme">Light</button>
  </header>
  <div id="backdrop" class="backdrop"></div>
  <div class="layout">
    <nav id="sidebar" class="sidebar" aria-label="Documentation sections">
      <a class="brand-block" href="index.html">
        <span class="wordmark">nivra<span class="wordmark-dot" aria-hidden="true"></span></span>
        <span class="brand-sub">Documentation</span>
      </a>
      ${renderSidebar(page.out)}
    </nav>
    <div class="main-wrap">
      <main class="content">
        <div class="eyebrow">${escapeHtml(page.group)}</div>
        ${rendered.html}
        ${pager}
        <footer class="site-footer">
          Source: <code>${escapeHtml(page.src)}</code> · Built with <code>scripts/build-docs.mjs</code> · Paper trading only.
        </footer>
      </main>
    </div>
    ${renderToc(rendered.toc)}
  </div>
  <script src="search-index.js"></script>
  <script src="app.js"></script>
</body>
</html>
`;
}

function copyAssets() {
  const srcAssets = path.join(ROOT, "docs", "assets");
  const dstAssets = path.join(OUT_DIR, "assets");
  fs.mkdirSync(dstAssets, { recursive: true });
  if (fs.existsSync(srcAssets)) {
    for (const name of fs.readdirSync(srcAssets)) {
      const src = path.join(srcAssets, name);
      const dst = path.join(dstAssets, name);
      if (fs.statSync(src).isFile()) {
        fs.copyFileSync(src, dst);
      }
    }
  }
  const interFont = path.join(ROOT, "rust", "nivra-web", "src", "web", "v2", "bundle", "inter.woff2");
  if (fs.existsSync(interFont)) {
    fs.copyFileSync(interFont, path.join(dstAssets, "inter.woff2"));
  }
}

function main() {
  fs.rmSync(OUT_DIR, { recursive: true, force: true });
  fs.mkdirSync(OUT_DIR, { recursive: true });
  copyAssets();
  fs.writeFileSync(path.join(OUT_DIR, "style.css"), CSS.trimStart(), "utf8");
  fs.writeFileSync(path.join(OUT_DIR, "app.js"), APP_JS.trimStart(), "utf8");
  // GitHub Pages marker so Jekyll does not alter files.
  fs.writeFileSync(path.join(OUT_DIR, ".nojekyll"), "", "utf8");

  const searchIndex = [];
  for (let i = 0; i < PAGES.length; i++) {
    const page = PAGES[i];
    const absSrc = path.join(ROOT, page.src);
    if (!fs.existsSync(absSrc)) {
      throw new Error(`Missing source Markdown file: ${page.src}`);
    }
    const md = fs.readFileSync(absSrc, "utf8");
    const rendered = renderMarkdown(md, page.src);
    const html = renderPage(page, i, rendered);
    fs.writeFileSync(path.join(OUT_DIR, page.out), html, "utf8");
    searchIndex.push({
      out: page.out,
      title: rendered.title || page.label,
      group: page.group,
      text: stripMarkdown(md).slice(0, 12000),
    });
  }

  fs.writeFileSync(
    path.join(OUT_DIR, "search-index.js"),
    `window.NIVRA_SEARCH_INDEX = ${JSON.stringify(searchIndex)};\n`,
    "utf8"
  );
  console.log(`docs_html_built pages=${PAGES.length} out=${path.relative(ROOT, OUT_DIR)}`);
}

main();
