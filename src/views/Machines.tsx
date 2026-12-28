import { useCallback, useEffect, useRef, useState, type FormEvent, type ReactNode } from "react";
import { listen } from "@tauri-apps/api/event";
import { FolderOpen, Monitor, Plus, RefreshCw, Trash2 } from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { ConfirmDialog } from "../components/ConfirmDialog";
import * as api from "../lib/tauri";
import { getErrorKind, getErrorMessage } from "../lib/error";
import { openUrl } from "../lib/openUrl";
import { formatRelativeTime } from "../lib/relativeTime";
import { cn } from "../utils";

const INSTALL_GUIDE = "https://github.com/xingkongliang/skills-manager#cli";
const LINK = "text-[13px] font-medium text-accent-light hover:underline focus-visible:underline outline-none disabled:pointer-events-none disabled:opacity-50";
const SMALL_BUTTON = "app-button-secondary px-3 py-1.5";

/** What the machine says, with the way out when it needs (a newer) Skills Manager. */
function Problem({ message, className }: { message: string; className?: string }) {
  const { t } = useTranslation();
  return (
    <div role="alert" className={cn("text-[13px] text-amber-700 dark:text-amber-300", className)}>
      <p className="whitespace-pre-wrap [overflow-wrap:anywhere]">{message.replace(INSTALL_GUIDE, "").trim()}</p>
      {message.includes(INSTALL_GUIDE) && (
        <button type="button" className={cn(LINK, "mt-1")} onClick={() => void openUrl(INSTALL_GUIDE)}>
          {t("machines.installGuide")}
        </button>
      )}
    </div>
  );
}

function Dialog({ title, onClose, children }: { title: string; onClose: () => void; children: ReactNode }) {
  const box = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      // The command palette can be open on top.
      if (document.activeElement !== document.body && !box.current!.contains(document.activeElement)) return;
      if (e.key === "Tab") {
        const fields = [...box.current!.querySelectorAll<HTMLElement>(":is(button, input, [tabindex]):not(:disabled)")];
        const at = fields.findIndex((field) => field === document.activeElement);
        if (at !== -1 && at !== (e.shiftKey ? 0 : fields.length - 1)) return;
        e.preventDefault();
        fields.at(e.shiftKey ? -1 : 0)?.focus();
        return;
      }
      if (e.key !== "Escape" || e.isComposing) return;
      e.preventDefault();
      onClose();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onClose]);

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center">
      <div className="absolute inset-0 bg-black/70 backdrop-blur-sm" onClick={onClose} />
      <div
        ref={box}
        role="dialog"
        aria-modal="true"
        aria-label={title}
        className="relative flex max-h-[calc(85vh/var(--app-scale))] w-full max-w-md flex-col gap-4 rounded-xl border border-border bg-surface p-5 shadow-2xl"
      >
        <h2 className="text-[14px] font-semibold text-primary">{title}</h2>
        {children}
      </div>
    </div>
  );
}

function AddDialog({
  replicas,
  onClose,
  onAdded,
}: {
  replicas: api.Replica[];
  onClose: () => void;
  onAdded: (preview: api.SyncReport) => void;
}) {
  const { t } = useTranslation();
  const [machines, setMachines] = useState<api.TailscaleMachine[]>([]);
  const [address, setAddress] = useState("");
  const [connecting, setConnecting] = useState(false);
  const [fingerprint, setFingerprint] = useState<string>();
  const [problem, setProblem] = useState<string>();
  const input = useRef<HTMLInputElement>(null);
  const closed = useRef(false);

  useEffect(() => {
    closed.current = false;
    api.listTailscaleMachines().then(setMachines, () => {});
    return () => {
      closed.current = true;
    };
  }, []);

  const target = address.trim();
  const host = target.slice(target.lastIndexOf("@") + 1);
  const name = machines.find((m) => m.address === host)?.name;
  const isAdded = (m: api.TailscaleMachine) =>
    replicas.some((r) => r.target.slice(r.target.lastIndexOf("@") + 1) === m.address);

  const pick = async (machine: api.TailscaleMachine) => {
    setAddress(machine.address);
    setProblem(undefined);
    const full = await api.getSshAddress(machine.address).catch(() => machine.address);
    // Another one may have been picked or typed meanwhile.
    setAddress((now) => (now === machine.address ? full : now));
    // The user name is the part that can be wrong.
    requestAnimationFrame(() => {
      if (input.current?.value !== full) return;
      input.current.focus();
      input.current.setSelectionRange(0, Math.max(0, full.lastIndexOf("@")));
    });
  };

  const connect = async (e: FormEvent) => {
    e.preventDefault();
    setConnecting(true);
    setProblem(undefined);
    try {
      const free = replicas.some((r) => r.name === name) ? undefined : name;
      const answer = await api.addReplica(target, free, fingerprint);
      if (answer.state === "unknown_host") setFingerprint(answer.fingerprint);
      else if (closed.current) await api.removeReplica(answer.preview);
      else onAdded(answer.preview);
    } catch (error) {
      setFingerprint(undefined);
      const message = getErrorMessage(error, t("common.error"));
      setProblem(
        getErrorKind(error) === "not_found"
          ? `${t("machines.notInstalled", { name: name ?? host })}\n${INSTALL_GUIDE}`
          : message,
      );
    } finally {
      setConnecting(false);
    }
  };

  const shown = machines.filter((m) => !isAdded(m));
  return (
    <Dialog
      title={fingerprint ? t("machines.unknownTitle", { name: name ?? host }) : t("machines.add")}
      onClose={onClose}
    >
      <form onSubmit={connect} className="flex min-h-0 flex-col gap-4">
        {fingerprint ? (
          <div className="space-y-2 text-[13px] text-tertiary">
            <p className="[overflow-wrap:anywhere]">{t("machines.fingerprint", { target })}</p>
            <p className="select-text break-all font-mono text-primary">{fingerprint}</p>
          </div>
        ) : (
          <>
            {shown.length > 0 && (
              <section className="flex min-h-0 flex-col gap-2">
                <h3 className="text-[13px] font-medium text-tertiary">{t("machines.tailnet")}</h3>
                <ul className="app-panel min-h-0 divide-y divide-border-subtle overflow-y-auto">
                  {shown.map((m) => (
                    <li key={m.address}>
                      <button
                        type="button"
                        disabled={!m.online || connecting}
                        aria-pressed={m.address === host}
                        onClick={() => void pick(m)}
                        className={cn(
                          "flex w-full items-center gap-3 px-3 py-2.5 text-left text-[13px] outline-none transition-colors hover:bg-surface-hover focus-visible:bg-surface-hover disabled:pointer-events-none disabled:opacity-50",
                          m.address === host && "bg-surface-active",
                        )}
                      >
                        <Monitor className="h-4 w-4 shrink-0 text-muted" />
                        <span className="min-w-0 flex-1 truncate font-medium text-primary">{m.name}</span>
                        <span className="text-muted">
                          {m.online
                            ? { linux: "Linux", windows: "Windows", macOS: "macOS" }[m.os]
                            : t("machines.offline")}
                        </span>
                      </button>
                    </li>
                  ))}
                </ul>
              </section>
            )}
            <label className="flex flex-col gap-2 text-[13px] font-medium text-tertiary">
              {t("machines.address")}
              <input
                ref={input}
                autoFocus
                value={address}
                onChange={(e) => setAddress(e.target.value)}
                placeholder="user@host"
                autoCapitalize="off"
                autoCorrect="off"
                spellCheck={false}
                readOnly={connecting}
                className="app-input font-mono font-normal"
              />
            </label>
          </>
        )}
        {problem && <Problem message={problem} className="min-h-0 overflow-y-auto" />}
        <div className="flex justify-end gap-2">
          {/* The field that had the focus is gone when the fingerprint shows. */}
          <button key={fingerprint} type="button" autoFocus={!!fingerprint} onClick={onClose} className={SMALL_BUTTON}>
            {t("common.cancel")}
          </button>
          <button type="submit" disabled={connecting || !target} className="app-button-primary px-3 py-1.5">
            {connecting ? t("machines.connecting") : fingerprint ? t("machines.trust") : t("machines.connect")}
          </button>
        </div>
      </form>
    </Dialog>
  );
}

function PreviewDialog({
  preview,
  onClose,
  onSync,
}: {
  preview: api.SyncReport;
  onClose: () => void;
  onSync: () => void;
}) {
  const { t } = useTranslation();
  const { name, differing } = preview;
  const steps = [...preview.skills, ...preview.presets];
  const names = (...actions: api.SyncAction[]) =>
    steps.filter((s) => actions.includes(s.action)).map((s) => s.name);
  const agents = preview.agents.filter((a) => a.action === "unavailable").map((a) => a.agent);
  const rows = [
    { key: "added", names: names("add") },
    { key: "updated", names: names("update", "replace") },
    { key: "same", names: names("adopt", "unchanged") },
    { key: "different", names: differing, note: t("machines.keptUntil") },
    { key: "removed", names: names("delete") },
    { key: "leftOut", names: preview.left_out },
    { key: "skippedLinks", names: preview.skipped_links },
    { key: "agentsSkipped", names: [...new Set(agents)] },
  ].filter((row) => row.names.length > 0);

  return (
    <Dialog title={t("machines.previewTitle", { name })} onClose={onClose}>
      {/* In the tab order, so that the keyboard can scroll it. */}
      <dl
        tabIndex={0}
        className="app-panel min-h-0 divide-y divide-border-subtle overflow-y-auto text-[13px] outline-none focus-visible:ring-2 focus-visible:ring-accent"
      >
        {rows.map((row) => (
          <div key={row.key} className="px-3 py-2.5">
            <dt className={cn("font-medium text-primary", row.note && "text-amber-700 dark:text-amber-300")}>
              {t(`machines.${row.key}`, { count: row.names.length })}
            </dt>
            <dd className="text-muted">
              <p className="line-clamp-2 [overflow-wrap:anywhere]" title={row.names.join(", ")}>
                {row.names.join(", ")}
              </p>
              {row.note && <p>{row.note}</p>}
            </dd>
          </div>
        ))}
      </dl>
      {!preview.git_paused && (
        <p className="text-[13px] text-tertiary">{t("machines.gitWillPause", { name })}</p>
      )}
      <div className="flex justify-end gap-2">
        <button type="button" autoFocus onClick={onClose} className={SMALL_BUTTON}>
          {t("common.cancel")}
        </button>
        <button type="button" onClick={onSync} className="app-button-primary px-3 py-1.5">
          {t("machines.previewSync")}
        </button>
      </div>
    </Dialog>
  );
}

export function Machines() {
  const { t, i18n } = useTranslation();
  const [replicas, setReplicas] = useState<api.Replica[]>();
  /** Why the list cannot be read. */
  const [unread, setUnread] = useState<string>();
  /** What this library is a copy of. A string is why that cannot be read. */
  const [own, setOwn] = useState<api.ReplicaStatus | string>();
  const [adding, setAdding] = useState(false);
  /** `added` just now: without a first sync it does not stay. */
  const [preview, setPreview] = useState<{ report: api.SyncReport; added: boolean }>();
  const [previewing, setPreviewing] = useState<string>();
  const [removing, setRemoving] = useState<api.Replica>();
  /** What `own` was when asked. */
  const [leaving, setLeaving] = useState<api.ReplicaStatus | string>();
  const loads = useRef({ started: 0, status: 0, rows: 0 });

  const fail = useCallback(
    (error: unknown) => {
      toast.error(getErrorMessage(error, t("common.error")));
    },
    [t],
  );

  const load = useCallback(async () => {
    const turn = ++loads.current.started;
    /** Whether this answer is newer than what is on screen. */
    const newer = (part: "status" | "rows") => {
      if (turn < loads.current[part]) return false;
      loads.current[part] = turn;
      return true;
    };
    const show = (status: api.ReplicaStatus | string) => {
      if (newer("status")) setOwn(status);
    };
    // This one can take long: the rows, or a later one, would be old by then.
    void api.getReplicaStatus().then(show, (error) => show(getErrorMessage(error, t("common.error"))));
    try {
      const rows = await api.listReplicas();
      if (newer("rows")) {
        setReplicas(rows);
        setUnread(undefined);
      }
      return rows;
    } catch (error) {
      if (newer("rows")) {
        setReplicas((rows) => rows ?? []);
        setUnread(getErrorMessage(error, t("common.error")));
      }
      throw error;
    }
  }, [t]);

  useEffect(() => {
    const reload = () => void load().catch(() => {});
    reload();
    const events = ["replicas-changed", "app-files-changed"].map((event) => listen(event, reload));
    // A sync into this library that changes no files sends no event. "x ago" grows too.
    const tick = setInterval(reload, 60_000);
    return () => {
      clearInterval(tick);
      events.forEach((event) => void event.then((stop) => stop(), () => {}));
    };
  }, [load]);

  const sync = async (machine: { name: string; target: string }, replace: string[] = []) => {
    const { name } = machine;
    setReplicas((rows) => rows?.map((r) => (r.name === name ? { ...r, syncing: true } : r)));
    try {
      const { warning } = await api.syncReplica(machine, replace, false);
      if (warning) toast.warning(warning);
      await load();
    } catch (error) {
      const rows = await load().catch(() => []);
      const row = rows.find((r) => r.name === name && r.target === machine.target);
      // Unless the row tells it already.
      if (row?.last_error !== getErrorMessage(error, "")) fail(error);
    }
  };

  const syncNow = async (replica: api.Replica) => {
    if (replica.last_synced_at) return sync(replica);
    setPreviewing(replica.name);
    try {
      setPreview({ report: await api.syncReplica(replica, [], true), added: false });
    } catch (error) {
      fail(error);
      void load().catch(() => {});
    } finally {
      setPreviewing(undefined);
    }
  };

  const closePreview = useCallback(() => {
    setPreview(undefined);
    if (preview?.added) api.removeReplica(preview.report).then(load).catch(fail);
  }, [preview, load, fail]);
  const closeAdd = useCallback(() => setAdding(false), []);

  if (!replicas || !own) return null;

  const ago = (ms: number) => t("machines.synced", { time: formatRelativeTime(ms, i18n.language) });
  const source = typeof own === "string" ? own : own.source && t("machines.copyOf", { name: own.source.name });
  const leavingSource = typeof leaving === "object" ? leaving.source : undefined;
  const saved = typeof own !== "string" && own.saved_copies;

  return (
    <div className="app-page">
      <div className="app-page-header flex min-h-10 items-center justify-between gap-3">
        <h1 className="app-page-title">{t("machines.title")}</h1>
        {!source && (
          <button
            type="button"
            disabled={!!previewing}
            onClick={() => setAdding(true)}
            className="app-button-primary px-3 py-2"
          >
            <Plus className="h-4 w-4" />
            {t("machines.add")}
          </button>
        )}
      </div>

      {source && (
        <section className="app-panel flex flex-wrap items-center gap-3 p-4">
          <div className="min-w-0 flex-1 text-[13px]">
            <h2 className="font-semibold text-primary [overflow-wrap:anywhere]">{source}</h2>
            <p className="text-muted">
              {typeof own !== "string" && own.last_applied_at ? `${ago(own.last_applied_at)}. ` : ""}
              {t("machines.gitPaused")}
            </p>
          </div>
          <button type="button" disabled={!!previewing} onClick={() => setLeaving(own)} className={SMALL_BUTTON}>
            {t("machines.stop")}
          </button>
        </section>
      )}

      {saved && (
        <section className="app-panel flex items-center gap-3 p-4">
          <h2 className="min-w-0 flex-1 text-[13px] font-semibold text-primary">{t("machines.savedCopies")}</h2>
          <button type="button" onClick={() => api.openSavedCopies().catch(fail)} className={SMALL_BUTTON}>
            <FolderOpen className="h-4 w-4" />
            {t("machines.openFolder")}
          </button>
        </section>
      )}

      {unread && <Problem message={unread} />}

      {replicas.length > 0 ? (
        <ul className="app-panel divide-y divide-border-subtle">
          {replicas.map((r) => {
            const busy = r.syncing || previewing === r.name;
            return (
              <li key={r.name} className="space-y-3 p-4 text-[13px]">
                <div className="flex flex-wrap items-center gap-3">
                  <Monitor className="h-5 w-5 shrink-0 text-muted" />
                  <div className="min-w-0 flex-1">
                    <h2 className="truncate font-semibold text-primary">{r.name}</h2>
                    <p className="truncate font-mono text-[12px] text-muted">{r.target}</p>
                  </div>
                  <span
                    className={cn(
                      "text-muted",
                      (r.last_error || r.differing.length > 0) && "text-amber-700 dark:text-amber-300",
                    )}
                    title={r.last_synced_at ? new Date(r.last_synced_at).toLocaleString(i18n.language) : undefined}
                  >
                    {[
                      r.last_error && t("machines.failed"),
                      !r.last_error &&
                        r.differing.length > 0 &&
                        t("machines.different", { count: r.differing.length }),
                      r.last_synced_at ? ago(r.last_synced_at) : t("machines.notSynced"),
                    ]
                      .filter(Boolean)
                      .join(" · ")}
                  </span>
                  <button
                    type="button"
                    disabled={busy || (!!previewing && !r.last_synced_at)}
                    onClick={() => void syncNow(r)}
                    className={SMALL_BUTTON}
                  >
                    <RefreshCw className={cn("h-4 w-4", busy && "animate-spin")} />
                    {t(busy ? "machines.syncing" : r.last_error ? "machines.retry" : "machines.sync")}
                  </button>
                  <button
                    type="button"
                    disabled={busy || !!previewing}
                    onClick={() => setRemoving(r)}
                    aria-label={`${t("machines.remove")}: ${r.name}`}
                    title={t("machines.remove")}
                    className="rounded-lg p-2 text-muted outline-none transition-colors hover:bg-surface-hover hover:text-secondary focus-visible:bg-surface-hover disabled:opacity-50"
                  >
                    <Trash2 className="h-4 w-4" />
                  </button>
                </div>
                {r.last_error && <Problem message={r.last_error} />}
                {r.left_out.length > 0 && (
                  <p className="text-amber-700 [overflow-wrap:anywhere] dark:text-amber-300">
                    {t("machines.leftOut", { count: r.left_out.length })}: {r.left_out.join(", ")}
                  </p>
                )}
                {r.differing.length > 0 && (
                  <div className="rounded-lg border border-amber-500/30 bg-amber-500/5 p-3">
                    <ul className="space-y-1.5">
                      {r.differing.map((item) => (
                        <li key={item} className="flex items-center gap-3">
                          <span className="min-w-0 flex-1 truncate font-medium text-secondary">{item}</span>
                          <button
                            type="button"
                            disabled={busy}
                            onClick={() => void sync(r, [item])}
                            aria-label={`${t("machines.replace")}: ${item}`}
                            className={LINK}
                          >
                            {t("machines.replace")}
                          </button>
                        </li>
                      ))}
                    </ul>
                    <div className="mt-3 flex items-center gap-3 border-t border-amber-500/20 pt-3">
                      <p className="min-w-0 flex-1 text-muted">{t("machines.savedFirst", { name: r.name })}</p>
                      {r.differing.length > 1 && (
                        <button type="button" disabled={busy} onClick={() => void sync(r, r.differing)} className={LINK}>
                          {t("machines.replaceAll")}
                        </button>
                      )}
                    </div>
                  </div>
                )}
              </li>
            );
          })}
        </ul>
      ) : (
        !source &&
        !unread && (
          <div className="flex min-h-[260px] flex-col items-center justify-center gap-4 text-[14px] text-muted">
            <Monitor className="h-12 w-12 text-faint" />
            {t("machines.empty")}
          </div>
        )
      )}

      {adding && (
        <AddDialog
          replicas={replicas}
          onClose={closeAdd}
          onAdded={(report) => {
            setAdding(false);
            setPreview({ report, added: true });
            void load().catch(fail);
          }}
        />
      )}
      {preview && (
        <PreviewDialog
          preview={preview.report}
          onClose={closePreview}
          onSync={() => {
            setPreview(undefined);
            void sync(preview.report);
          }}
        />
      )}
      <ConfirmDialog
        open={removing !== undefined}
        title={`${t("machines.remove")}: ${removing?.name}`}
        message={t("machines.removeMessage", { name: removing?.name })}
        confirmLabel={t("machines.remove")}
        onClose={() => setRemoving(undefined)}
        onConfirm={() => api.removeReplica(removing!).then(load).then(() => {}).catch(fail)}
      />
      <ConfirmDialog
        open={leaving !== undefined}
        title={t("machines.stop")}
        message={t("machines.stopMessage", { name: leavingSource?.name ?? t("machines.otherMachine") })}
        confirmLabel={t("machines.stop")}
        tone="warning"
        onClose={() => setLeaving(undefined)}
        onConfirm={async () => {
          try {
            const lost = await api.leaveSource(leavingSource?.id);
            if (lost) toast.warning(lost);
          } catch (error) {
            fail(error);
          }
          await load().catch(fail);
        }}
      />
    </div>
  );
}
