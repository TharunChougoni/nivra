import { ChevronRight, FileText, Folder, Microscope } from "lucide-react";
import { useState } from "react";
import { laneHref } from "../../app/router";
import { useWorkspace } from "../../app/workspace";
import { clock, datetime } from "../../data";
import {
  LABELS,
  RESEARCH,
  RESEARCH_LOOP_LABELS,
  STRATEGIES,
  TRIGGER_LABELS,
  laneLabel,
  plain,
} from "../../labels";
import { useRead, useRevision } from "../../reads";
import type {
  ResearchExperiment,
  ResearchFile,
  ResearchFinding,
  ResearchResponse,
  TriggerRow,
} from "../../types";
import { cn } from "../../ui/cn";
import { Markdown } from "../../ui/Markdown";
import { PageHeader } from "../../ui/PageHeader";
import { Rise, Stagger } from "../../ui/motion";
import { Empty, Loadable, Panel, StatusMark } from "../../ui/primitives";
import { Table } from "../../ui/Table";
import { TurnRow } from "../lanes/parts";
import { ResearchLoop } from "./Loop";

/** What a trigger row says in words: its kinds and reasons, or the row's own reason. */
export function triggerWhy(row: TriggerRow): string {
  const parts = (row.triggers ?? []).map((t) =>
    [
      t.kind && plain(t.kind, TRIGGER_LABELS),
      t.reason && plain(t.reason, TRIGGER_LABELS).toLowerCase(),
    ]
      .filter(Boolean)
      .join(" · "),
  );
  const more = (row.count ?? parts.length) - parts.length;
  if (more > 0) parts.push(`+${more}`);
  if (parts.length) return parts.join(", ");
  return row.reason ? plain(row.reason, TRIGGER_LABELS) : plain(null);
}

function Record({ research }: { research: ResearchResponse | null }) {
  const memory = research?.memory;
  if (!memory || memory.unavailable)
    return <Empty icon={Microscope} title={RESEARCH.recordUnavailable} />;
  const ideas = memory.ideas ?? [];
  if (!ideas.length)
    return <Empty icon={Microscope} title={RESEARCH.noIdeas} />;
  const byIdea = <T extends { idea_id?: number | null }>(
    rows: T[] | undefined,
    id: number,
  ) => (rows ?? []).filter((row) => row.idea_id === id);
  return (
    <ul className="max-h-[560px] divide-y divide-line-subtle overflow-y-auto">
      {ideas.map((idea) => {
        const experiments: ResearchExperiment[] = byIdea(
          memory.experiments,
          idea.id,
        );
        const findings: ResearchFinding[] = byIdea(memory.findings, idea.id);
        return (
          <li key={idea.id} className="space-y-1.5 px-4 py-3">
            <div className="flex flex-wrap items-baseline gap-2 text-caption text-text-3">
              <span className="num">#{idea.id}</span>
              {idea.family && <span>{plain(idea.family)}</span>}
              <span className="ml-auto">
                {plain(idea.status, RESEARCH_LOOP_LABELS)}
              </span>
            </div>
            <p className="text-body text-text">
              {idea.hypothesis ?? plain(null)}
            </p>
            {idea.falsifier && (
              <p className="text-dense text-text-3">
                {RESEARCH.falsifier}: {idea.falsifier}
              </p>
            )}
            {experiments.length > 0 && (
              <div className="flex flex-wrap items-center gap-2 text-dense">
                <span className="text-text-3">{RESEARCH.experiments}</span>
                {experiments.map((e) => (
                  <StatusMark
                    key={e.id}
                    status={
                      e.verdict === "keep"
                        ? "ok"
                        : e.verdict === "reject"
                          ? "fault"
                          : "pending"
                    }
                    title={e.reason ?? undefined}
                  >
                    #{e.ordinal ?? e.id}{" "}
                    {plain(e.verdict ?? e.status, RESEARCH_LOOP_LABELS)}
                  </StatusMark>
                ))}
              </div>
            )}
            {findings.map((f) => (
              <div key={f.id} className="text-dense">
                <span className="text-text-3">{RESEARCH.findings}: </span>
                <span className="text-text-2">{f.claim}</span>
                {f.next_test && (
                  <span className="text-text-3">
                    {" "}
                    · {RESEARCH.nextTest}: {f.next_test}
                  </span>
                )}
              </div>
            ))}
          </li>
        );
      })}
    </ul>
  );
}

function OpenedFile({ path, revision }: { path: string; revision: string }) {
  const opened = useRead(
    (api) => api.researchFiles(path),
    `${path}|${revision}`,
  );
  return (
    <Loadable state={opened.state} hasValue={!!opened.value} rows={6}>
      {opened.value && <FileView file={opened.value} />}
    </Loadable>
  );
}

function FileView({ file }: { file: ResearchFile }) {
  if (file.text == null)
    return <Empty icon={FileText} title={RESEARCH.notText} />;
  return (
    <div className="space-y-2">
      {file.path.toLowerCase().endsWith(".md") ? (
        <Markdown text={file.text} className="text-dense" />
      ) : (
        <pre className="overflow-x-auto font-mono text-caption whitespace-pre-wrap text-text-2">
          {file.text}
        </pre>
      )}
      {file.truncated && (
        <p className="text-caption text-text-3">{RESEARCH.cutShort}</p>
      )}
    </div>
  );
}

/** A read-only browser over the research workspace: folders on the left, one file on the right. */
function WorkspaceBrowser({ revision }: { revision: string }) {
  const [dir, setDir] = useState("");
  const [file, setFile] = useState<string | null>(null);
  const listing = useRead(
    (api) => api.researchFiles(dir),
    `${dir}|${revision}`,
  );
  const crumbs = dir ? dir.split("/") : [];
  const join = (name: string) => (dir ? `${dir}/${name}` : name);
  return (
    <div className="grid gap-4 lg:grid-cols-12">
      <div className="space-y-2 lg:col-span-4">
        <nav
          aria-label={RESEARCH.workspace}
          className="flex flex-wrap items-center gap-1 text-dense"
        >
          <button
            type="button"
            className="text-accent hover:underline"
            onClick={() => (setDir(""), setFile(null))}
          >
            {RESEARCH.top}
          </button>
          {crumbs.map((part, i) => (
            <span key={i} className="flex items-center gap-1">
              <ChevronRight className="size-3 text-text-4" aria-hidden />
              <button
                type="button"
                className="text-accent hover:underline"
                onClick={() => (
                  setDir(crumbs.slice(0, i + 1).join("/")),
                  setFile(null)
                )}
              >
                {part}
              </button>
            </span>
          ))}
        </nav>
        <Loadable
          state={listing.state}
          hasValue={!!listing.value}
          rows={4}
          unavailableText={RESEARCH.workspaceUnavailable}
        >
          {listing.value?.entries?.length ? (
            <ul className="max-h-[480px] divide-y divide-line-subtle overflow-y-auto rounded border border-line-subtle">
              {listing.value.entries.map((entry) => {
                const path = join(entry.name);
                const Icon = entry.kind === "dir" ? Folder : FileText;
                return (
                  <li key={entry.name}>
                    <button
                      type="button"
                      aria-current={file === path ? "true" : undefined}
                      className={cn(
                        "flex w-full items-center gap-2 px-3 py-1.5 text-left text-dense hover:bg-surface-2",
                        file === path && "bg-surface-2",
                      )}
                      onClick={() =>
                        entry.kind === "dir"
                          ? (setDir(path), setFile(null))
                          : setFile(path)
                      }
                    >
                      <Icon
                        className="size-3.5 shrink-0 text-text-3"
                        aria-hidden
                      />
                      <span className="truncate text-text">{entry.name}</span>
                      <span className="num ml-auto shrink-0 text-caption text-text-4">
                        {entry.modified_ms ? datetime(entry.modified_ms) : ""}
                      </span>
                    </button>
                  </li>
                );
              })}
            </ul>
          ) : (
            <Empty icon={Folder} title={RESEARCH.emptyFolder} />
          )}
          {listing.value?.truncated && (
            <p className="text-caption text-text-3">{RESEARCH.folderCut}</p>
          )}
        </Loadable>
      </div>
      <div className="min-w-0 lg:col-span-8">
        {file ? (
          <OpenedFile path={file} revision={revision} />
        ) : (
          <Empty icon={FileText} title={RESEARCH.chooseFile} />
        )}
      </div>
    </div>
  );
}

export function ResearchPage() {
  const [state] = useWorkspace();
  const revision = useRevision("agent");
  const research = useRead((api) => api.research(), revision);
  const body = research.value;
  const turns = body?.turns ?? [];
  return (
    <Stagger className="space-y-4">
      <Rise>
        <PageHeader route="research" />
      </Rise>
      <Rise>
        <Panel title={STRATEGIES.loop}>
          <ResearchLoop loop={state.summary?.research_loop} />
        </Panel>
      </Rise>
      <div className="grid gap-4 xl:grid-cols-12">
        <Rise className="xl:col-span-5">
          <Panel
            fill
            title={RESEARCH.turns}
            description={RESEARCH.turnsHint}
            flush
          >
            <Loadable state={research.state} hasValue={!!body} rows={4}>
              {turns.length ? (
                <ul className="max-h-[560px] overflow-y-auto [&>li]:border-b [&>li]:border-line-subtle">
                  {turns.map((t) => (
                    <TurnRow
                      key={t.turn_id}
                      turn={t}
                      href={laneHref("research", t.turn_id)}
                    />
                  ))}
                </ul>
              ) : (
                <Empty title={RESEARCH.noTurns} />
              )}
            </Loadable>
          </Panel>
        </Rise>
        <Rise className="xl:col-span-7">
          <Panel
            fill
            title={RESEARCH.record}
            description={RESEARCH.recordHint}
            flush
          >
            <Loadable state={research.state} hasValue={!!body} rows={4}>
              <Record research={body} />
            </Loadable>
          </Panel>
        </Rise>
      </div>
      <Rise>
        <Panel title={RESEARCH.workspace} description={RESEARCH.workspaceHint}>
          {body && body.workspace?.available === false ? (
            <Empty icon={Folder} title={RESEARCH.workspaceUnavailable} />
          ) : (
            <WorkspaceBrowser revision={revision} />
          )}
        </Panel>
      </Rise>
      <Rise>
        <Panel
          title={RESEARCH.journal}
          description={RESEARCH.journalHint}
          flush
        >
          <Table<TriggerRow>
            caption={RESEARCH.journal}
            rows={body?.triggers ?? []}
            rowKey={(row, i) => `${row.at_ms ?? ""}-${row.event}-${i}`}
            maxHeight="max-h-[480px]"
            empty={<Empty title={RESEARCH.noTriggers} />}
            columns={[
              {
                key: "time",
                header: RESEARCH.time,
                numeric: true,
                render: (row) => clock(row.at_ms),
              },
              {
                key: "event",
                header: RESEARCH.event,
                render: (row) => plain(row.event, LABELS),
              },
              {
                key: "lane",
                header: RESEARCH.lane,
                render: (row) => (row.lane ? laneLabel(row.lane) : "—"),
              },
              {
                key: "why",
                header: RESEARCH.why,
                className: "min-w-[240px] whitespace-normal",
                render: (row) => triggerWhy(row),
              },
            ]}
          />
        </Panel>
      </Rise>
    </Stagger>
  );
}
