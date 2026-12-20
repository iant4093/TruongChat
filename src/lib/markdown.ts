/**
 * Safe, zero-HTML Markdown and syntax-highlighting tokenizer.
 *
 * Parses user messages into strongly-typed React-renderable AST tokens without
 * ever invoking `dangerouslySetInnerHTML`, `innerHTML`, or injecting raw `<script>`
 * / `<svg>` markup. All links are validated to `http://` or `https://` only.
 */

export type InlineToken =
  | { type: 'text'; value: string }
  | { type: 'bold'; children: InlineToken[] }
  | { type: 'italic'; children: InlineToken[] }
  | { type: 'strike'; children: InlineToken[] }
  | { type: 'spoiler'; children: InlineToken[] }
  | { type: 'code'; value: string }
  | { type: 'emote'; name: string }
  | { type: 'mention'; label: string }
  | { type: 'link'; url: string; label: string };

export type BlockToken =
  | { type: 'paragraph'; children: InlineToken[] }
  | { type: 'blockquote'; children: InlineToken[] }
  | { type: 'codeblock'; lang: string; code: string }
  | { type: 'list'; items: InlineToken[][] };

export interface CodeHighlightSpan {
  kind: 'plain' | 'keyword' | 'string' | 'comment' | 'number' | 'type' | 'punct';
  text: string;
}

const SAFE_URL_RE = /^https?:\/\/[^\s<>"'`]+$/i;
const URL_START_RE = /https?:\/\/[^\s<>"')\]`]+/i;

export function isSafeHttpUrl(raw: string): boolean {
  try {
    const trimmed = raw.trim();
    if (!SAFE_URL_RE.test(trimmed)) return false;
    const parsed = new URL(trimmed);
    return parsed.protocol === 'http:' || parsed.protocol === 'https:';
  } catch {
    return false;
  }
}

export function parseInline(
  input: string,
  depth = 0,
  mentionNames?: readonly string[],
): InlineToken[] {
  if (depth > 4 || input.length === 0) {
    return input.length > 0 ? [{ type: 'text', value: input }] : [];
  }

  const tokens: InlineToken[] = [];
  let cursor = 0;

  const pushText = (text: string) => {
    if (!text) return;
    const last = tokens[tokens.length - 1];
    if (last && last.type === 'text') {
      last.value += text;
    } else {
      tokens.push({ type: 'text', value: text });
    }
  };

  while (cursor < input.length) {
    const rest = input.slice(cursor);

    // Inline code: `...`
    if (rest[0] === '`') {
      const end = rest.indexOf('`', 1);
      if (end > 1) {
        tokens.push({ type: 'code', value: rest.slice(1, end) });
        cursor += end + 1;
        continue;
      }
    }

    // Markdown link: [label](https://...)
    if (rest[0] === '[') {
      const mdLink = rest.match(/^\[([^\]\n]{1,200})\]\((https?:\/\/[^\s)<>]+)\)/i);
      if (mdLink && isSafeHttpUrl(mdLink[2])) {
        tokens.push({ type: 'link', label: mdLink[1], url: mdLink[2] });
        cursor += mdLink[0].length;
        continue;
      }
    }

    // Bold: **...**
    if (rest.startsWith('**')) {
      const end = rest.indexOf('**', 2);
      if (end > 2) {
        tokens.push({
          type: 'bold',
          children: parseInline(rest.slice(2, end), depth + 1, mentionNames),
        });
        cursor += end + 2;
        continue;
      }
    }

    // Strikethrough: ~~...~~
    if (rest.startsWith('~~')) {
      const end = rest.indexOf('~~', 2);
      if (end > 2) {
        tokens.push({
          type: 'strike',
          children: parseInline(rest.slice(2, end), depth + 1, mentionNames),
        });
        cursor += end + 2;
        continue;
      }
    }

    // Spoiler: ||...||
    if (rest.startsWith('||')) {
      const end = rest.indexOf('||', 2);
      if (end > 2) {
        tokens.push({
          type: 'spoiler',
          children: parseInline(rest.slice(2, end), depth + 1, mentionNames),
        });
        cursor += end + 2;
        continue;
      }
    }

    // Italic: *...*
    if (rest[0] === '*' && rest[1] && rest[1] !== ' ' && rest[1] !== '*') {
      const end = rest.indexOf('*', 1);
      if (end > 1 && rest[end - 1] !== ' ') {
        tokens.push({
          type: 'italic',
          children: parseInline(rest.slice(1, end), depth + 1, mentionNames),
        });
        cursor += end + 1;
        continue;
      }
    }

    // Bare HTTP(S) URL
    const urlMatch = rest.match(URL_START_RE);
    if (urlMatch && urlMatch.index === 0) {
      let url = urlMatch[0];
      while (/[.,;:!?]$/.test(url)) {
        url = url.slice(0, -1);
      }
      if (isSafeHttpUrl(url)) {
        tokens.push({ type: 'link', url, label: url });
        cursor += url.length;
        continue;
      }
    }

    // Custom emote shortcode: :name:
    if (rest[0] === ':') {
      const emoteMatch = rest.match(/^:([a-zA-Z0-9_]{2,32}):/);
      if (emoteMatch) {
        tokens.push({ type: 'emote', name: emoteMatch[1] });
        cursor += emoteMatch[0].length;
        continue;
      }
    }

    // @mention (prefer known multi-word display names before falling back to single-token handle)
    if (
      rest[0] === '@' &&
      (cursor === 0 || /\s|\(/.test(input[cursor - 1]))
    ) {
      if (mentionNames && mentionNames.length > 0) {
        const lowerRest = rest.slice(1).toLowerCase();
        let bestMatch = '';
        for (const name of mentionNames) {
          if (!name || name.length <= bestMatch.length) continue;
          if (!lowerRest.startsWith(name.toLowerCase())) continue;
          const after = rest[1 + name.length];
          if (after === undefined || /[\s.,!?;:)\]]/.test(after)) {
            bestMatch = rest.slice(0, 1 + name.length);
          }
        }
        if (bestMatch) {
          tokens.push({ type: 'mention', label: bestMatch });
          cursor += bestMatch.length;
          continue;
        }
      }
      const mentionMatch = rest.match(/^@([a-zA-Z0-9_.-]{1,24})/);
      if (mentionMatch) {
        tokens.push({ type: 'mention', label: mentionMatch[0] });
        cursor += mentionMatch[0].length;
        continue;
      }
    }

    pushText(rest[0]);
    cursor += 1;
  }

  return tokens;
}

export function parseMarkdown(
  input: string,
  mentionNames?: readonly string[],
): BlockToken[] {
  const normalized = input.replace(/\r\n/g, '\n');
  const lines = normalized.split('\n');
  const blocks: BlockToken[] = [];
  let i = 0;

  while (i < lines.length) {
    const line = lines[i];

    // Fenced code block ```lang
    if (line.trimStart().startsWith('```')) {
      const lang = line.trimStart().slice(3).trim().slice(0, 24);
      const codeLines: string[] = [];
      i += 1;
      while (i < lines.length && !lines[i].trimStart().startsWith('```')) {
        codeLines.push(lines[i]);
        i += 1;
      }
      if (i < lines.length) i += 1;
      blocks.push({ type: 'codeblock', lang, code: codeLines.join('\n') });
      continue;
    }

    // Blockquote lines
    if (line.trimStart().startsWith('> ')) {
      const quoteLines: string[] = [];
      while (i < lines.length && lines[i].trimStart().startsWith('> ')) {
        quoteLines.push(lines[i].trimStart().slice(2));
        i += 1;
      }
      blocks.push({ type: 'blockquote', children: parseInline(quoteLines.join('\n'), 0, mentionNames) });
      continue;
    }

    // Bullet list
    if (/^[-*]\s+/.test(line.trimStart())) {
      const items: InlineToken[][] = [];
      while (i < lines.length && /^[-*]\s+/.test(lines[i].trimStart())) {
        items.push(parseInline(lines[i].trimStart().replace(/^[-*]\s+/, ''), 0, mentionNames));
        i += 1;
      }
      blocks.push({ type: 'list', items });
      continue;
    }

    // Blank line separator
    if (line.trim() === '') {
      i += 1;
      continue;
    }

    // Regular paragraph (combine adjacent non-special lines)
    const paraLines: string[] = [];
    while (
      i < lines.length &&
      lines[i].trim() !== '' &&
      !lines[i].trimStart().startsWith('```') &&
      !lines[i].trimStart().startsWith('> ') &&
      !/^[-*]\s+/.test(lines[i].trimStart())
    ) {
      paraLines.push(lines[i]);
      i += 1;
    }
    blocks.push({ type: 'paragraph', children: parseInline(paraLines.join('\n'), 0, mentionNames) });
  }

  return blocks;
}

const KEYWORDS = new Set([
  'async',
  'await',
  'break',
  'case',
  'const',
  'continue',
  'crate',
  'default',
  'else',
  'enum',
  'export',
  'false',
  'fn',
  'for',
  'from',
  'function',
  'if',
  'impl',
  'import',
  'in',
  'interface',
  'let',
  'loop',
  'match',
  'mod',
  'mut',
  'new',
  'null',
  'pub',
  'return',
  'self',
  'Self',
  'static',
  'struct',
  'super',
  'switch',
  'trait',
  'true',
  'try',
  'type',
  'typeof',
  'undefined',
  'unsafe',
  'use',
  'var',
  'where',
  'while',
]);

const CODE_TOKEN_RE =
  /(\/\/[^\n]*|\/\*[\s\S]*?\*\/|#[^\n]*|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`|\b\d+(?:\.\d+)?(?:_[a-zA-Z0-9]+)?\b|\b[A-Z][a-zA-Z0-9_]*\b|\b[a-z_][a-zA-Z0-9_]*\b)/g;

export function highlightCodeLine(code: string, lang: string): CodeHighlightSpan[] {
  const spans: CodeHighlightSpan[] = [];
  const lowerLang = lang.toLowerCase();
  const hashComments = lowerLang === 'py' || lowerLang === 'python' || lowerLang === 'sh' || lowerLang === 'bash' || lowerLang === 'toml' || lowerLang === 'yaml';
  let lastIndex = 0;

  CODE_TOKEN_RE.lastIndex = 0;
  let match: RegExpExecArray | null;
  while ((match = CODE_TOKEN_RE.exec(code)) !== null) {
    if (match.index > lastIndex) {
      spans.push({ kind: 'plain', text: code.slice(lastIndex, match.index) });
    }
    const token = match[0];
    if (token.startsWith('//') || token.startsWith('/*')) {
      spans.push({ kind: 'comment', text: token });
    } else if (token.startsWith('#')) {
      spans.push({ kind: hashComments ? 'comment' : 'plain', text: token });
    } else if (token.startsWith('"') || token.startsWith("'") || token.startsWith('`')) {
      spans.push({ kind: 'string', text: token });
    } else if (/^\d/.test(token)) {
      spans.push({ kind: 'number', text: token });
    } else if (KEYWORDS.has(token)) {
      spans.push({ kind: 'keyword', text: token });
    } else if (/^[A-Z]/.test(token)) {
      spans.push({ kind: 'type', text: token });
    } else {
      spans.push({ kind: 'plain', text: token });
    }
    lastIndex = match.index + token.length;
  }

  if (lastIndex < code.length) {
    spans.push({ kind: 'plain', text: code.slice(lastIndex) });
  }
  return spans;
}
