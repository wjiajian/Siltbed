import { Fragment, useMemo, type ReactNode } from "react";
import {
  parseSafeMarkdown,
  type MdBlockNode,
  type MdInlineNode,
  type TableCellAlign,
} from "../utils/markdown";
import { Icon } from "./Icon";

export interface MarkdownViewProps {
  content: string;
  /** When true, displays unrendered raw text without the fallback notice. */
  raw?: boolean;
  /** Optional extra class name on the outer container (e.g. "md-muted"). */
  className?: string;
}

function formatTargetMeta(url: string, title: string | null): string {
  if (url.length > 0 && title !== null && title.length > 0) {
    return `（${url} · ${title}）`;
  }
  if (url.length > 0) {
    return `（${url}）`;
  }
  if (title !== null && title.length > 0) {
    return `（${title}）`;
  }
  return "（）";
}

function alignClass(align: TableCellAlign): string | undefined {
  switch (align) {
    case "left":
      return "md-align-left";
    case "center":
      return "md-align-center";
    case "right":
      return "md-align-right";
    default:
      return undefined;
  }
}

function renderInlineNodes(nodes: readonly MdInlineNode[]): ReactNode {
  return nodes.map((node, idx) => {
    switch (node.type) {
      case "text":
        return <Fragment key={idx}>{node.text}</Fragment>;
      case "code_inline":
        return (
          <code key={idx} className="md-code-inline">
            {node.code}
          </code>
        );
      case "break":
        return <br key={idx} />;
      case "strong":
        return <strong key={idx}>{renderInlineNodes(node.children)}</strong>;
      case "em":
        return <em key={idx}>{renderInlineNodes(node.children)}</em>;
      case "s":
        return <s key={idx}>{renderInlineNodes(node.children)}</s>;
      case "link":
        return (
          <span key={idx} className="md-link">
            <span className="md-link-text">{renderInlineNodes(node.children)}</span>
            <span className="md-link-meta">{formatTargetMeta(node.href, node.title)}</span>
          </span>
        );
      case "image":
        return (
          <span key={idx} className="md-image">
            <span className="md-image-prefix">图片：</span>
            {node.alt.length > 0 && (
              <span className="md-image-alt">{renderInlineNodes(node.alt)}</span>
            )}
            <span className="md-link-meta">{formatTargetMeta(node.src, node.title)}</span>
          </span>
        );
    }
  });
}

function renderBlockNodes(nodes: readonly MdBlockNode[], inList = false): ReactNode {
  return nodes.map((node, idx) => {
    switch (node.type) {
      case "paragraph":
        return (
          <p
            key={idx}
            className={node.tight ? "md-p md-p-tight bidi-isolate" : "md-p bidi-isolate"}
          >
            {renderInlineNodes(node.children)}
          </p>
        );

      case "heading":
        return (
          <div key={idx} className={`md-heading md-h${node.level} bidi-isolate`}>
            {renderInlineNodes(node.children)}
          </div>
        );

      case "blockquote":
        return (
          <blockquote key={idx} className="md-blockquote">
            {renderBlockNodes(node.children, inList)}
          </blockquote>
        );

      case "bullet_list": {
        const listEl = (
          <ul className="md-ul">
            {node.items.map((item, itemIdx) => (
              <li key={itemIdx} className="md-ul-item">
                {renderBlockNodes(item.children, true)}
              </li>
            ))}
          </ul>
        );
        return inList ? (
          <Fragment key={idx}>{listEl}</Fragment>
        ) : (
          <div key={idx} className="md-list-scroll">
            {listEl}
          </div>
        );
      }

      case "ordered_list": {
        const listEl = (
          <ol className="md-ol">
            {node.items.map((item, itemIdx) => (
              <li key={itemIdx} className="md-ol-item">
                <span className="md-ol-marker">{item.marker ?? ""}</span>
                <div className="md-ol-body">{renderBlockNodes(item.children, true)}</div>
              </li>
            ))}
          </ol>
        );
        return inList ? (
          <Fragment key={idx}>{listEl}</Fragment>
        ) : (
          <div key={idx} className="md-list-scroll">
            {listEl}
          </div>
        );
      }

      case "code_block":
        return (
          <div key={idx} className="md-code-block">
            {node.info.length > 0 && (
              <div className="md-code-lang bidi-isolate">{node.info}</div>
            )}
            <pre className="md-pre bidi-isolate">
              <code className="md-code">{node.code}</code>
            </pre>
          </div>
        );

      case "table":
        return (
          <div key={idx} className="md-table-scroll">
            <table className="md-table">
              {node.head.length > 0 && (
                <thead>
                  {node.head.map((row, rIdx) => (
                    <tr key={rIdx}>
                      {row.cells.map((cell, cIdx) => (
                        <th key={cIdx} className={alignClass(cell.align)}>
                          <span className="bidi-isolate">{renderInlineNodes(cell.children)}</span>
                        </th>
                      ))}
                    </tr>
                  ))}
                </thead>
              )}
              {node.body.length > 0 && (
                <tbody>
                  {node.body.map((row, rIdx) => (
                    <tr key={rIdx}>
                      {row.cells.map((cell, cIdx) => (
                        <td key={cIdx} className={alignClass(cell.align)}>
                          <span className="bidi-isolate">{renderInlineNodes(cell.children)}</span>
                        </td>
                      ))}
                    </tr>
                  ))}
                </tbody>
              )}
            </table>
          </div>
        );

      case "hr":
        return <hr key={idx} className="md-hr" />;
    }
  });
}

export function MarkdownView({ content, raw = false, className }: MarkdownViewProps) {
  const doc = useMemo(() => (raw ? null : parseSafeMarkdown(content)), [content, raw]);
  const rootClass = className ? `md-root ${className}` : "md-root";

  if (raw) {
    return (
      <div className={rootClass}>
        <p className="body-text md-raw bidi-isolate">{content}</p>
      </div>
    );
  }

  if (!doc || doc.fallback) {
    return (
      <div className={rootClass}>
        <p className="md-fallback-notice" role="status">
          <Icon name="info" size={16} />
          <span>这段内容按原文显示</span>
        </p>
        <p className="body-text md-raw bidi-isolate">{doc ? doc.rawText : content}</p>
      </div>
    );
  }

  return (
    <div className={`${rootClass} md-rendered bidi-isolate`}>
      {renderBlockNodes(doc.nodes)}
    </div>
  );
}
