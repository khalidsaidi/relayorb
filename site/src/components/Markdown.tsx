import { marked, type Tokens } from "marked";
import { CodeBlock } from "@/components/CodeBlock";

const slug = (text: string) => text.toLowerCase().replace(/[^\w]+/g, "-").replace(/^-|-$/g, "");

/** A heading's text, and its ID: the one it names as `{#id}`, or one made from the text. */
function heading(token: Tokens.Heading) {
  const [, text, id] = token.text.match(/^(.*?)(?: \{#([\w-]+)\})?$/) ?? [];
  return { text, id: id ?? slug(text) };
}

export function headings(source: string) {
  return marked
    .lexer(source)
    .filter((token): token is Tokens.Heading => token.type === "heading" && token.depth === 2)
    .map(heading);
}

/** Renders the repository's own Markdown. It isn't made for text by strangers. */
export function Markdown({ source, id }: { source: string; id: string }) {
  return (
    <div className="prose">
      {marked.lexer(source).map((token, index) => {
        if (token.type === "code") {
          const title = token.lang?.match(/title="([^"]+)"/)?.[1] ?? "";
          return <CodeBlock key={index} title={title} code={token.text} snippetId={`docs_${id}`} />;
        }
        if (token.type === "heading") {
          const { text, id: anchor } = heading(token as Tokens.Heading);
          const Tag = token.depth === 2 ? "h2" : "h3";
          return (
            <Tag key={index} id={anchor}>
              <a href={`#${anchor}`} dangerouslySetInnerHTML={{ __html: marked.parseInline(text) as string }} />
            </Tag>
          );
        }
        const html = marked.parser([token]);
        if (token.type === "table") {
          return <div key={index} className="table" tabIndex={0} dangerouslySetInnerHTML={{ __html: html }} />;
        }
        return html && <div key={index} dangerouslySetInnerHTML={{ __html: html }} />;
      })}
    </div>
  );
}
