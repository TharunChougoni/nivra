import ReactMarkdown from "react-markdown";
import type { Components } from "react-markdown";
import remarkGfm from "remark-gfm";
import { cn } from "./cn";

interface MdNode {
  type: string;
  value?: string;
  children?: MdNode[];
}
/**
 * Raw HTML in model text is shown as the literal characters the model wrote,
 * never parsed: `<script>` and `<img onerror>` stay inert text.
 */
function remarkHtmlAsText() {
  const walk = (node: MdNode) => {
    if (node.type === "html") node.type = "text";
    node.children?.forEach(walk);
  };
  return (tree: MdNode) => walk(tree);
}

const SAFE_URL = /^(https?:|mailto:)/i;
/** Only web and mail links survive; anything else loses its href. */
export function safeUrl(url: string): string | null {
  const trimmed = url.trim();
  return SAFE_URL.test(trimmed) ? trimmed : null;
}

const components: Components = {
  a: ({ href, children }) =>
    href ? (
      <a href={href} target="_blank" rel="noopener noreferrer">
        {children}
      </a>
    ) : (
      <span>{children}</span>
    ),
  img: () => null,
};

/** Model prose rendered as React elements from markdown (GFM), with no raw HTML. */
export function Markdown({
  text,
  dim = false,
  className,
}: {
  text: string;
  dim?: boolean;
  className?: string;
}) {
  return (
    <div className={cn("prose-chat", dim && "prose-dim", className)}>
      <ReactMarkdown
        remarkPlugins={[remarkGfm, remarkHtmlAsText]}
        urlTransform={(url) => safeUrl(url) ?? ""}
        components={components}
        disallowedElements={["img"]}
      >
        {text}
      </ReactMarkdown>
    </div>
  );
}
