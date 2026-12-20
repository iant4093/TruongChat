import React from 'react';
import { ExternalLink } from 'lucide-react';
import type { CustomEmote, LinkPreview } from '../../types/ipc';
import {
  highlightCodeLine,
  isSafeHttpUrl,
  parseMarkdown,
  type InlineToken,
} from '../../lib/markdown';
import { copyText } from '../../lib/clipboard';
import { openExternalUrl } from '../../lib/daemonClient';
import { toast } from '../../store/feedback';

const SpoilerSpan: React.FC<{
  children: React.ReactNode;
}> = ({ children }) => {
  const [revealed, setRevealed] = React.useState(false);
  return (
    <button
      type="button"
      className={`chat-spoiler${revealed ? ' is-revealed' : ''}`}
      aria-pressed={revealed}
      aria-label={revealed ? 'Hide spoiler' : 'Reveal spoiler'}
      data-revealed={revealed ? 'true' : 'false'}
      onClick={(e) => {
        e.stopPropagation();
        setRevealed((v) => !v);
      }}
    >
      <span className="chat-spoiler-inner" aria-hidden={!revealed}>
        {children}
      </span>
    </button>
  );
};

function renderInline(
  tokens: InlineToken[],
  customEmotes: CustomEmote[],
  keyPrefix: string,
): React.ReactNode {
  return tokens.map((tok, idx) => {
    const key = `${keyPrefix}-${idx}`;
    switch (tok.type) {
      case 'text':
        return <React.Fragment key={key}>{tok.value}</React.Fragment>;
      case 'bold':
        return <strong key={key}>{renderInline(tok.children, customEmotes, key)}</strong>;
      case 'italic':
        return <em key={key}>{renderInline(tok.children, customEmotes, key)}</em>;
      case 'strike':
        return <del key={key}>{renderInline(tok.children, customEmotes, key)}</del>;
      case 'spoiler':
        return (
          <SpoilerSpan key={key}>
            {renderInline(tok.children, customEmotes, key)}
          </SpoilerSpan>
        );
      case 'code':
        return (
          <code key={key} className="chat-inline-code">
            {tok.value}
          </code>
        );
      case 'mention':
        return (
          <span key={key} className="chat-mention">
            {tok.label}
          </span>
        );
      case 'emote': {
        const found = customEmotes.find((e) => e.name === tok.name);
        return (
          <span
            key={key}
            className={`chat-custom-emote${found ? ' is-known' : ''}`}
            title={`:${tok.name}:`}
          >
            :{tok.name}:
          </span>
        );
      }
      case 'link':
        return (
          <button
            key={key}
            type="button"
            className="chat-message-link"
            onClick={() => {
              void openExternalUrl(tok.url).catch((err) =>
                toast.error(err, 'Could not open link'),
              );
            }}
          >
            <span>{tok.label}</span>
          </button>
        );
      default:
        return null;
    }
  });
}

export const LinkPreviewCard: React.FC<{ preview: LinkPreview }> = React.memo(({ preview }) => {
  if (!isSafeHttpUrl(preview.url)) return null;
  const open = () => {
    void openExternalUrl(preview.url).catch((err) =>
      toast.error(err, 'Could not open link'),
    );
  };
  return (
    <button type="button" className="chat-link-preview" onClick={open}>
      <div className="chat-link-preview-body">
        <div className="chat-link-preview-site">
          <span>{preview.site_name ?? new URL(preview.url).hostname}</span>
          <ExternalLink size={11} />
        </div>
        {preview.title && <div className="chat-link-preview-title">{preview.title}</div>}
        {preview.description && (
          <div className="chat-link-preview-desc">{preview.description}</div>
        )}
      </div>
    </button>
  );
});
LinkPreviewCard.displayName = 'LinkPreviewCard';

const MAX_HIGHLIGHT_LINES = 500;
const MAX_HIGHLIGHT_LINE_LEN = 2000;
const COPY_RESET_MS = 1500;

const CodeBlock: React.FC<{
  lang: string;
  code: string;
  keyPrefix: string;
}> = React.memo(({ lang, code, keyPrefix }) => {
  const [copied, setCopied] = React.useState(false);
  const resetTimerRef = React.useRef<number | null>(null);
  const mountedRef = React.useRef(true);

  React.useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (resetTimerRef.current !== null) {
        window.clearTimeout(resetTimerRef.current);
      }
    };
  }, []);

  const handleCopy = async (e: React.MouseEvent<HTMLButtonElement>) => {
    e.stopPropagation();
    const ok = await copyText(code);
    if (!mountedRef.current) return;
    if (!ok) {
      toast.error('Could not copy code');
      return;
    }
    setCopied(true);
    if (resetTimerRef.current !== null) {
      window.clearTimeout(resetTimerRef.current);
    }
    resetTimerRef.current = window.setTimeout(() => {
      resetTimerRef.current = null;
      if (mountedRef.current) {
        setCopied(false);
      }
    }, COPY_RESET_MS);
  };

  const lines = React.useMemo(() => code.split('\n'), [code]);
  const label = lang.trim() || 'code';

  return (
    <div className="chat-codeblock">
      <div className="chat-codeblock-header">
        <span className="chat-codeblock-lang">{label}</span>
        <button
          type="button"
          className={`chat-codeblock-copy-btn${copied ? ' is-copied' : ''}`}
          aria-label={copied ? 'Copied code block' : 'Copy code block'}
          onClick={(e) => void handleCopy(e)}
        >
          <span>{copied ? 'Copied!' : 'Copy'}</span>
        </button>
      </div>
      <pre>
        <code>
          {lines.map((line, lIdx) => {
            const shouldHighlight =
              lIdx < MAX_HIGHLIGHT_LINES && line.length <= MAX_HIGHLIGHT_LINE_LEN;
            return (
              <div key={`${keyPrefix}-l-${lIdx}`}>
                {shouldHighlight ? (
                  highlightCodeLine(line, lang).map((span, sIdx) => (
                    <span
                      key={`${keyPrefix}-s-${lIdx}-${sIdx}`}
                      className={`tok-${span.kind}`}
                    >
                      {span.text}
                    </span>
                  ))
                ) : (
                  <span className="tok-plain">{line}</span>
                )}
                {line.length === 0 ? '\n' : null}
              </div>
            );
          })}
        </code>
      </pre>
    </div>
  );
});
CodeBlock.displayName = 'CodeBlock';

export const MessageContent: React.FC<{
  content: string;
  customEmotes: CustomEmote[];
  linkPreview: LinkPreview | null;
  mentionNames?: readonly string[];
}> = React.memo(({ content, customEmotes, linkPreview, mentionNames }) => {
  const blocks = React.useMemo(
    () => parseMarkdown(content, mentionNames),
    [content, mentionNames],
  );

  return (
    <div className="chat-message-content selectable">
      {blocks.map((block, bIdx) => {
        const key = `b-${bIdx}`;
        if (block.type === 'codeblock') {
          return (
            <CodeBlock key={key} lang={block.lang} code={block.code} keyPrefix={key} />
          );
        }
        if (block.type === 'blockquote') {
          return (
            <blockquote key={key} className="chat-blockquote">
              {renderInline(block.children, customEmotes, key)}
            </blockquote>
          );
        }
        if (block.type === 'list') {
          return (
            <ul key={key} className="chat-list">
              {block.items.map((item, iIdx) => (
                <li key={`${key}-i-${iIdx}`}>
                  {renderInline(item, customEmotes, `${key}-i-${iIdx}`)}
                </li>
              ))}
            </ul>
          );
        }
        return (
          <p key={key} className="chat-paragraph">
            {renderInline(block.children, customEmotes, key)}
          </p>
        );
      })}

      {linkPreview && <LinkPreviewCard preview={linkPreview} />}
    </div>
  );
});
MessageContent.displayName = 'MessageContent';
