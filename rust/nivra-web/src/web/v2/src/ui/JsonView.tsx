import type { ReactNode } from "react";
import type { JsonValue } from "../pages/lanes/blocks";
import { plain } from "../labels";
import { yesNo } from "../operational";
import { cn } from "./cn";

const isObject = (v: JsonValue): v is { [key: string]: JsonValue } =>
  v !== null && typeof v === "object" && !Array.isArray(v);
const isScalar = (v: JsonValue) => v === null || typeof v !== "object";

function Scalar({ value }: { value: JsonValue }) {
  if (value === null || value === "")
    return <span className="text-text-4">—</span>;
  if (typeof value === "boolean")
    return <span className="text-text-2">{yesNo(value)}</span>;
  if (typeof value === "number")
    return (
      <span className="num text-text">{value.toLocaleString("en-IN")}</span>
    );
  return <span className="text-text">{String(value)}</span>;
}

/** A list of scalars as one compact, comma-separated line. */
function Compact({ items }: { items: JsonValue[] }) {
  if (!items.length) return <span className="text-text-4">—</span>;
  return (
    <span className="text-text">
      {items.map((v, i) => (
        <span key={i}>
          {i > 0 && <span className="text-text-4">, </span>}
          <Scalar value={v} />
        </span>
      ))}
    </span>
  );
}

function Row({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="grid grid-cols-[minmax(0,8.5rem)_minmax(0,1fr)] gap-3 py-1">
      <dt className="truncate text-text-3" title={label}>
        {label}
      </dt>
      <dd className="min-w-0 break-words">{children}</dd>
    </div>
  );
}

function Group({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="py-1">
      <div className="text-text-2">{label}</div>
      <div className="mt-0.5 ml-1 border-l border-line-subtle pl-3">
        {children}
      </div>
    </div>
  );
}

function Entries({
  value,
}: {
  value: { [key: string]: JsonValue } | JsonValue[];
}) {
  const entries: [string, JsonValue][] = Array.isArray(value)
    ? value.map((v, i) => [`${i + 1}`, v])
    : Object.entries(value);
  if (!entries.length) return <span className="text-text-4">—</span>;
  return (
    <dl>
      {entries.map(([key, v]) => {
        const label = Array.isArray(value) ? `#${key}` : plain(key);
        if (Array.isArray(v) && v.every(isScalar))
          return (
            <Row key={key} label={label}>
              <Compact items={v} />
            </Row>
          );
        if (isObject(v) || Array.isArray(v))
          return (
            <Group key={key} label={label}>
              <Entries value={v} />
            </Group>
          );
        return (
          <Row key={key} label={label}>
            <Scalar value={v} />
          </Row>
        );
      })}
    </dl>
  );
}

/**
 * Parsed JSON as labelled rows: nested objects as indented groups, lists of
 * plain values as one compact line. Keys read as words, values as text.
 */
export function JsonView({
  value,
  className,
}: {
  value: { [key: string]: JsonValue } | JsonValue[];
  className?: string;
}) {
  return (
    <div className={cn("text-dense leading-5", className)}>
      <Entries value={value} />
    </div>
  );
}
