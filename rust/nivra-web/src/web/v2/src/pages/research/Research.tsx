import { ChevronRight, FileText, Folder } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { laneHref } from "../../app/router";
import { useWorkspace } from "../../app/workspace";
import { clock, datetime } from "../../data";
import {
  LABELS,
  RESEARCH,
  STRATEGIES,
  TRIGGER_LABELS,
  laneLabel,
  plain,
  triggerSummary,
} from "../../labels";
import { useRead, useRevision } from "../../reads";
import type { ArenaId, ResearchFile, TriggerRow } from "../../types";
import { ARENA_ORDER } from "../../types";
import { cn } from "../../ui/cn";
import { Markdown } from "../../ui/Markdown";
import { PageHeader } from "../../ui/PageHeader";
import { Rise, Stagger } from "../../ui/motion";
import { Empty, Loadable, Panel } from "../../ui/primitives";
import { Table } from "../../ui/Table";
import { TurnRow } from "../lanes/parts";
import { ResearchLoop } from "./Loop";
import { ArenaBoard, ArenaDetail, Comparisons } from "./Lineage";

/** What a trigger row says in words: its kinds and reasons, or the row's own reason. */
export function triggerWhy(row: TriggerRow): string {
  const triggers = row.triggers ?? [];
  const parts = triggers
    .map((t) => triggerSummary(t.kind, t.reason))
    .filter((part): part is string => part !== null);
  const more = (row.count ?? triggers.length) - triggers.length;
  if (more > 0) parts.push(`+${more}`);
  if (parts.length) return parts.join(", ");
  return row.reason ? plain(row.reason, TRIGGER_LABELS) : plain(null);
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
function WorkspaceBrowser({
  revision,
  openPath,
}: {
  revision: string;
  openPath: string | null;
}) {
  const [dir, setDir] = useState("");
  const [file, setFile] = useState<string | null>(null);
  useEffect(() => {
    if (!openPath) return;
    const clean = openPath.replace(/^\/+|\/+$/g, "");
    if (!clean) return;
    const slash = clean.lastIndexOf("/");
    setDir(slash >= 0 ? clean.slice(0, slash) : "");
    setFile(clean);
  }, [openPath]);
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
  const researchRev = useRevision("research");
  const agentRev = useRevision("agent");
  const revision = `${researchRev}|${agentRev}`;
  const research = useRead((api) => api.research(), revision);
  const body = research.value;
  const turns = body?.turns ?? [];
  const arenas = body?.arenas ?? [];
  const loopArenas = state.summary?.research_loop?.arenas ?? [];
  const [selectedArena, setSelectedArena] = useState<ArenaId>("cash_swing");
  const [openFile, setOpenFile] = useState<string | null>(null);
  const workspaceRef = useRef<HTMLDivElement>(null);

  const selectedData = useMemo(() => {
    const found = arenas.find((a) => a.arena === selectedArena);
    if (found) return found;
    return {
      arena: selectedArena,
      partition: null,
      lifetime_trials: 0,
      prior_effective: 0,
      explore: {
        scored: 0,
        passed: 0,
        rejected: 0,
        invalid: 0,
        failed: 0,
        pending: 0,
        best: null,
        best_passing: null,
        trajectory: [],
      },
      candidates: [],
      families: [],
      promotion_counts: {
        forward: 0,
        eligible: 0,
        probation: 0,
        demoted: 0,
        retired: 0,
      },
      ideas: [],
    };
  }, [arenas, selectedArena]);

  const handleOpenFile = (path: string) => {
    setOpenFile(path);
    workspaceRef.current?.scrollIntoView?.({
      behavior: "smooth",
      block: "start",
    });
  };

  // Keep selectedArena valid if ARENA_ORDER is ever narrowed.
  const activeArena: ArenaId = ARENA_ORDER.includes(selectedArena)
    ? selectedArena
    : "cash_swing";

  return (
    <Stagger className="space-y-4">
      <Rise>
        <PageHeader
          route="research"
          actions={
            <a
              href={laneHref("research")}
              className="inline-flex h-8 items-center gap-1.5 rounded-control border border-line bg-raised px-3 text-dense font-medium text-text transition-colors duration-[120ms] hover:border-line-strong hover:text-accent"
            >
              {RESEARCH.openLane}
            </a>
          }
        />
      </Rise>
      <Rise>
        <Panel title={STRATEGIES.loop}>
          <ResearchLoop
            loop={state.summary?.research_loop}
            plan={body?.plan}
          />
        </Panel>
      </Rise>
      <Rise>
        <Loadable state={research.state} hasValue={!!body} rows={5}>
          <ArenaBoard
            arenas={arenas}
            loopArenas={loopArenas}
            selected={activeArena}
            onSelect={setSelectedArena}
          />
        </Loadable>
      </Rise>
      <Rise>
        <Loadable state={research.state} hasValue={!!body} rows={6}>
          <ArenaDetail
            key={activeArena}
            arena={selectedData}
            events={body?.memory?.events ?? []}
            onOpenFile={handleOpenFile}
          />
        </Loadable>
      </Rise>
      <Rise>
        <div ref={workspaceRef}>
          <Panel
            title={RESEARCH.workspace}
            description={RESEARCH.workspaceHint}
          >
            {body && body.workspace?.available === false ? (
              <Empty icon={Folder} title={RESEARCH.workspaceUnavailable} />
            ) : (
              <WorkspaceBrowser revision={revision} openPath={openFile} />
            )}
          </Panel>
        </div>
      </Rise>
      <div className="grid gap-4 xl:grid-cols-12">
        <Rise className="xl:col-span-7">
          <Panel
            fill
            title={RESEARCH.turns}
            description={RESEARCH.turnsHint}
            flush
          >
            <Loadable state={research.state} hasValue={!!body} rows={4}>
              {turns.length ? (
                <ul className="max-h-[420px] overflow-y-auto [&>li]:border-b [&>li]:border-line-subtle">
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
        <Rise className="xl:col-span-5">
          <Panel
            fill
            title={RESEARCH.comparisons}
            description={RESEARCH.comparisonsHint}
            flush
          >
            <Loadable state={research.state} hasValue={!!body} rows={4}>
              <Comparisons research={body} />
            </Loadable>
          </Panel>
        </Rise>
      </div>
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
            maxHeight="max-h-[420px]"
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
