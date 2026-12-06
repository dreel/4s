import { DevicePanel, Modulators } from "./components/Devices";
import { Arrangement } from "./components/Arrangement";
import { AssistantPanel } from "./components/Assistant";
import { assistantAvailable, toggleAssistant, useAssistant } from "./assistant";
import { Console } from "./components/Console";
import { Editor } from "./components/Editor";
import { MidiPanel, ProjectPanel, RenderPanel } from "./components/Panels";
import { SeatBadge, SeatChooser } from "./components/Seats";
import { desktop } from "./desktop";
import { act, app, client, launch, undo, useApp, useLive, useRecent } from "./store";

const LIFECYCLE_LABELS: Record<string, string> = {
  connected: "using running daemon",
  "started-owned": "daemon started by app (stops on quit)",
  "started-detached": "daemon started in background",
  external: "external daemon",
};

function HistoryButtons() {
  const h = useApp((s) => s.history);
  const btn = "px-2 py-0.5 rounded border border-zinc-700 text-xs text-zinc-300 hover:border-zinc-500 disabled:opacity-30";
  return (
    <div className="flex gap-1" data-testid="history" data-undo={h.undoCount} data-redo={h.redoCount}>
      <button className={btn} disabled={!h.undo} title={h.undo ? `undo ${h.undo}` : "nothing to undo"} data-testid="undo" onClick={() => void undo()}>
        undo
      </button>
      <button className={btn} disabled={!h.redo} title={h.redo ? `redo ${h.redo}` : "nothing to redo"} data-testid="redo" onClick={() => void undo(true)}>
        redo
      </button>
    </div>
  );
}

function inTextField(): boolean {
  const t = document.activeElement as HTMLElement | null;
  return !!t && (t.tagName === "INPUT" || t.tagName === "TEXTAREA" || t.isContentEditable);
}

/** Undo/redo shortcuts. In Electron they come from the app menu (Edit >
 * Undo, Redo); in a plain browser, from Cmd/Ctrl+Z, Shift+Cmd/Ctrl+Z, and
 * Ctrl+Y. A focused text field keeps its own undo. */
export function installUndoKeys() {
  if (desktop) {
    desktop.onHistory((what) => {
      if (inTextField()) document.execCommand(what);
      else void undo(what === "redo");
    });
    return;
  }
  window.addEventListener("keydown", (e) => {
    if (inTextField() || !(e.metaKey || e.ctrlKey) || e.altKey) return;
    const key = e.key.toLowerCase();
    if (key === "z" || key === "y") {
      e.preventDefault();
      void undo(key === "y" || e.shiftKey);
    }
  });
}

function AssistantToggle() {
  const open = useAssistant((s) => s.open);
  return (
    <button
      className={`px-2 py-0.5 rounded border text-xs ${open ? "border-zinc-400 text-zinc-100" : "border-zinc-700 text-zinc-300 hover:border-zinc-500"}`}
      title="assistant (Cmd-K)"
      onClick={() => toggleAssistant()}
      data-testid="assistant-toggle"
      data-open={open}
    >
      assistant
    </button>
  );
}

function Header() {
  const connection = useApp((s) => s.connection);
  const audio = useApp((s) => s.snapshot?.audio);
  const error = useApp((s) => s.error);
  const color = connection === "open" ? "bg-emerald-500" : connection === "connecting" ? "bg-amber-500" : "bg-red-500";
  return (
    <header className="flex items-center gap-4 px-4 py-2 border-b border-zinc-800">
      <div className="text-lg font-black tracking-tight">
        4S <span className="text-xs font-normal text-zinc-500">sequencer + synthesizer set</span>
      </div>
      <div className="flex items-center gap-2 text-xs text-zinc-400" data-testid="connection" data-state={connection}>
        <div className={`w-2 h-2 rounded-full ${color}`} />
        {connection} <span className="text-zinc-600">{client.url}</span>
      </div>
      <div className="text-xs text-zinc-500" data-testid="lifecycle" data-lifecycle={launch.lifecycle}>
        {LIFECYCLE_LABELS[launch.lifecycle] ?? launch.lifecycle}
      </div>
      {connection === "open" && <SeatBadge />}
      <HistoryButtons />
      {audio && (
        <div className="text-xs text-zinc-500" data-testid="audio-status" title={audio.error ?? ""}>
          audio: {audio.backend}
          {audio.device ? ` - ${audio.device}` : ""} @ {audio.sample_rate} Hz
        </div>
      )}
      {assistantAvailable && <AssistantToggle />}
      {connection === "open" && <PreviewToggle />}
      <RollbackNotice />
      {error && (
        <button className="ml-auto text-xs text-red-400 truncate max-w-[40%]" title="dismiss" onClick={() => app.set({ error: null })} data-testid="error">
          {error}
        </button>
      )}
    </header>
  );
}

/** Enter preview mode (RFC 0015); the banner below the header ends it. */
function PreviewToggle() {
  const active = useApp((s) => s.preview.active);
  if (active) return null;
  return (
    <button
      className="px-2 py-0.5 rounded border border-zinc-700 text-xs text-zinc-300 hover:border-amber-400"
      title="preview: your edits apply here but are not sent until you send them"
      onClick={() => void act(client.call("preview.begin", {}))}
      data-testid="preview-toggle"
    >
      preview
    </button>
  );
}

/** While previewing: what is held, what conflicts, and send or cancel. */
function PreviewBanner() {
  const p = useApp((s) => s.preview);
  if (!p.active) return null;
  const btn = "px-2 py-0.5 rounded border text-xs";
  const conflicts = p.conflicts.length;
  return (
    <div
      className="flex items-center gap-3 px-4 py-1.5 bg-amber-500/15 border-b border-amber-500/60 text-xs text-amber-200"
      data-testid="preview-banner"
      data-held={p.held.length}
      data-conflicts={conflicts}
    >
      <span className="font-bold tracking-wide text-amber-300">PREVIEW</span>
      <span>your edits are not sent</span>
      <span className="text-amber-300/80" data-testid="preview-counts">
        {p.held.length} held{conflicts ? `, ${conflicts} conflicted` : ""}
      </span>
      {conflicts > 0 && (
        <span className="text-orange-300 truncate max-w-[40%]" title={p.conflicts.map((c) => `${c.key}: ${c.by ?? "someone"} set ${JSON.stringify(c.value)}`).join("\n")}>
          changed meanwhile by {[...new Set(p.conflicts.map((c) => c.by ?? "someone"))].join(", ")}
        </span>
      )}
      <div className="ml-auto flex gap-2">
        <button
          className={`${btn} border-amber-400 text-amber-100 hover:bg-amber-500/20`}
          title="send every held edit at once (one undo step)"
          onClick={() => void act(client.call("preview.commit", {}))}
          data-testid="preview-send"
        >
          send
        </button>
        <button
          className={`${btn} border-zinc-600 text-zinc-300 hover:border-zinc-400`}
          title="drop the held edits"
          onClick={() => void act(client.call("preview.cancel", {}))}
          data-testid="preview-cancel"
        >
          cancel
        </button>
      </div>
    </div>
  );
}

/** In a jam: one of our edits came back with the authority's values. */
function RollbackNotice() {
  const r = useLive((s) => s.rollback);
  const shown = useRecent(r?.at, 4000);
  if (!r || !shown) return null;
  return (
    <div className="text-xs text-amber-400 truncate max-w-[35%]" data-testid="rollback" title={r.text}>
      {r.text}
    </div>
  );
}

export function App() {
  const ready = useApp((s) => s.snapshot !== null);
  const assistantOpen = useAssistant((s) => s.open);
  return (
    <div className="flex flex-col h-full">
      <Header />
      <PreviewBanner />
      <div className="flex flex-1 min-h-0">
        <div className="flex flex-col flex-1 min-w-0">
          {!ready ? (
            <div className="m-auto flex flex-col items-center gap-2 text-sm text-zinc-500" data-testid="waiting">
              <div>waiting for 4sd at {client.url} ...</div>
              {launch.error && <div className="text-red-400" data-testid="daemon-error">{launch.error}</div>}
              {launch.lifecycle === "external" && <div>start it with: 4s daemon start</div>}
            </div>
          ) : (
            <main className="flex flex-col gap-3 p-4 overflow-auto *:shrink-0">
              <SeatChooser />
              <Console />
              <DevicePanel />
              <Modulators />
              <Arrangement />
              <Editor />
              <div className="grid grid-cols-3 gap-3">
                <MidiPanel />
                <ProjectPanel />
                <RenderPanel />
              </div>
            </main>
          )}
        </div>
        {assistantOpen && <AssistantPanel />}
      </div>
    </div>
  );
}
