import React from 'react';
import { ExternalLink } from 'lucide-react';
import type { CustomEmote, LinkPreview } from '../../types/ipc';
import {
  highlightCodeLine,
  isSafeHttpUrl,
  parseMarkdown,
  type InlineToken,
} from '../../lib/markdown';
import { openExternalUrl } from '../../lib/daemonClient';
import { toast } from '../../store/feedback';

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
        return <s key={key}>{renderInline(tok.children, customEmotes, key)}</s>;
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

export const LinkPreviewCard: React.FC<{ preview: LinkPreview }> = ({ preview }) => {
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
};

export const MessageContent: React.FC<{
  content: string;
  customEmotes: CustomEmote[];
  linkPreview: LinkPreview | null;
}> = ({ content, customEmotes, linkPreview }) => {
  const blocks = parseMarkdown(content);

  return (
    <div className="chat-message-content selectable">
      {blocks.map((block, bIdx) => {
        const key = `b-${bIdx}`;
        if (block.type === 'codeblock') {
          const lines = block.code.split('\n');
          return (
            <div key={key} className="chat-codeblock">
              <div className="chat-codeblock-header">
                <span>{block.lang || 'text'}</span>
              </div>
              <pre>
                <code>
                  {lines.map((line, lIdx) => (
                    <div key={`${key}-l-${lIdx}`}>
                      {highlightCodeLine(line, block.lang).map((span, sIdx) => (
                        <span
                          key={`${key}-s-${lIdx}-${sIdx}`}
                          className={`tok-${span.kind}`}
                        >
                          {span.text}
                        </span>
                      ))}
                      {line.length === 0 ? '\n' : null}
                    </div>
                  ))}
                </code>
              </pre>
            </div>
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
};
