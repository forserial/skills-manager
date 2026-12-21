/* eslint-disable react-refresh/only-export-components */
import { createContext, useContext, useState, useEffect, useCallback, useRef, type ReactNode } from "react";
import { listen } from "@tauri-apps/api/event";
import type { AppUpdateInfo, ManagedSkill, Project, Preset, ToolInfo } from "../lib/tauri";
import * as api from "../lib/tauri";
import i18n from "../i18n";
import { applyTextSize } from "../lib/textScale";
import { toast } from "sonner";
import { useEvaluationRuns, type EvaluationContextState } from "./useEvaluationRuns";
import { onPresetBindingsChanged } from "../lib/presetStatus";
import {
  getHermesUsageSignals,
  onCurationNotesChanged,
  type HermesUsageSummary,
} from "../lib/curationApi";

function normalizeUsageSignals(raw: unknown): Record<string, HermesUsageSummary> {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) {
    return {};
  }
  return raw as Record<string, HermesUsageSummary>;
}

interface AppState extends EvaluationContextState {
  presets: Preset[];
  /** Backend-tracked "last applied to default targets". Drives the "Applied to..." status, not the sidebar selection. */
  activePreset: Preset | null;
  /** Frontend-only "currently being viewed/edited" preset. Persisted to localStorage. UI selection. */
  viewedPreset: Preset | null;
  tools: ToolInfo[];
  managedSkills: ManagedSkill[];
  projects: Project[];
  /** Non-waking Hermes usage summaries keyed by skill id (loaded asynchronously). */
  hermesUsageSignals: Record<string, HermesUsageSummary>;
  loading: boolean;
  appError: string | null;
  helpOpen: boolean;
  detailSkillId: string | null;
  /** Result of the last app-version check. Notification only: installing an
   *  update is always started by the user from Settings. */
  appUpdate: AppUpdateInfo | null;
  refreshAppUpdate: () => Promise<AppUpdateInfo>;
  refreshAppData: () => Promise<void>;
  refreshPresets: () => Promise<void>;
  refreshTools: () => Promise<void>;
  refreshManagedSkills: () => Promise<boolean>;
  refreshProjects: () => Promise<void>;
  refreshHermesUsageSignals: () => Promise<void>;
  setViewedPresetId: (id: string) => void;
  applyPresetToDefault: (id: string) => Promise<void>;
  clearAppError: () => void;
  openHelp: () => void;
  closeHelp: () => void;
  openSkillDetailById: (skillId: string) => void;
  closeSkillDetail: () => void;
}

const VIEWED_PRESET_LS_KEY = "skills-manager.viewedPresetId";
const LEGACY_VIEWED_PRESET_LS_KEY = "skills-manager.viewedScenarioId";

const AppContext = createContext<AppState | null>(null);

export function AppProvider({ children }: { children: ReactNode }) {
  const SKILL_UPDATE_TOAST_ID = "skill-update-available";
  const APP_UPDATE_TOAST_ID = "app-update-available";
  const AUTO_UPDATED_TOAST_ID = "skill-auto-updated";
  const AUTO_UPDATE_HELD_BACK_TOAST_ID = "skill-auto-update-held-back";
  const AUTO_UPDATE_FAILED_TOAST_ID = "skill-auto-update-failed";
  const [presets, setPresets] = useState<Preset[]>([]);
  const [presetsLoaded, setPresetsLoaded] = useState(false);
  const [activePreset, setActivePreset] = useState<Preset | null>(null);
  const [viewedPresetId, setViewedPresetIdState] = useState<string | null>(() => {
    try {
      return localStorage.getItem(VIEWED_PRESET_LS_KEY) || localStorage.getItem(LEGACY_VIEWED_PRESET_LS_KEY);
    } catch {
      return null;
    }
  });
  const [tools, setTools] = useState<ToolInfo[]>([]);
  const [managedSkills, setManagedSkills] = useState<ManagedSkill[]>([]);
  const [projects, setProjects] = useState<Project[]>([]);
  const [hermesUsageSignals, setHermesUsageSignals] = useState<Record<string, HermesUsageSummary>>({});
  const [loading, setLoading] = useState(true);
  const [appError, setAppError] = useState<string | null>(null);
  const [helpOpen, setHelpOpen] = useState(false);
  const [detailSkillId, setDetailSkillId] = useState<string | null>(null);
  const [appUpdate, setAppUpdate] = useState<AppUpdateInfo | null>(null);
  const skillUpdateCheckedRef = useRef(false);
  const appUpdateCheckedRef = useRef(false);
  const lastUpdateNotificationRef = useRef<string | null>(null);
  const lastActivePresetIdRef = useRef<string | null>(null);
  const hermesUsageReqRef = useRef(0);
  const skillsFetchSeqRef = useRef(0);
  const skillsCommittedSeqRef = useRef(0);
  const pendingSkillNotePatchesRef = useRef<
    Map<string, { note: string | null; atSeq: number }>
  >(new Map());
  const evaluation = useEvaluationRuns(managedSkills);

  const setTranslatedError = useCallback((key: string) => {
    setAppError(i18n.t("common.loadFailed", { item: i18n.t(key) }));
  }, []);

  const refreshPresets = useCallback(async () => {
    try {
      const [s, active] = await Promise.all([
        api.getPresets(),
        api.getActivePreset().catch(() => null),
      ]);
      setPresets(s);
      setPresetsLoaded(true);
      setActivePreset(active);
      const previousActiveId = lastActivePresetIdRef.current;
      const nextActiveId = active?.id ?? null;
      if (previousActiveId !== nextActiveId) {
        lastActivePresetIdRef.current = nextActiveId;
        // Carry the sidebar along only when the user was viewing the old
        // active preset — that way an external switch (e.g. CLI) follows,
        // but a user who's browsing some other preset isn't yanked away.
        // Skip the initial load (previousActiveId === null) entirely so a
        // persisted viewedPreset from localStorage isn't clobbered.
        if (nextActiveId && previousActiveId !== null) {
          setViewedPresetIdState((current) => {
            if (current !== previousActiveId) return current;
            try {
              localStorage.setItem(VIEWED_PRESET_LS_KEY, nextActiveId);
            } catch {
              // localStorage may be unavailable; selection is still tracked in memory.
            }
            return nextActiveId;
          });
        }
      }
      setAppError(null);
    } catch (e) {
      console.error("Failed to load presets:", e);
      setTranslatedError("common.presets");
    }
  }, [setTranslatedError]);

  const refreshTools = useCallback(async () => {
    try {
      const t = await api.getToolStatus();
      setTools(t);
      setAppError(null);
    } catch (e) {
      console.error("Failed to load tools:", e);
      setTranslatedError("common.agents");
    }
  }, [setTranslatedError]);

  const refreshProjects = useCallback(async () => {
    try {
      const p = await api.getProjects();
      setProjects(p);
    } catch (e) {
      console.error("Failed to load projects:", e);
    }
  }, []);

  // Load non-waking Hermes usage signals out-of-band so initial skill paint is never blocked.
  const refreshHermesUsageSignals = useCallback(async () => {
    const seq = ++hermesUsageReqRef.current;
    try {
      const raw = await getHermesUsageSignals();
      if (hermesUsageReqRef.current !== seq) return;
      setHermesUsageSignals(normalizeUsageSignals(raw));
    } catch (e) {
      if (hermesUsageReqRef.current !== seq) return;
      console.error("Failed to load Hermes usage signals:", e);
      setHermesUsageSignals({});
    }
  }, []);

  const commitManagedSkillsSnapshot = useCallback(
    (reqSeq: number, fetchedSkills: ManagedSkill[]): ManagedSkill[] | null => {
      if (reqSeq < skillsCommittedSeqRef.current) {
        return null;
      }
      skillsCommittedSeqRef.current = reqSeq;

      const patches = pendingSkillNotePatchesRef.current;
      for (const [skillId, patch] of patches.entries()) {
        if (patch.atSeq <= reqSeq) {
          patches.delete(skillId);
        }
      }

      const mergedSkills =
        patches.size === 0
          ? fetchedSkills
          : fetchedSkills.map((skill) => {
              const patch = patches.get(skill.id);
              return patch ? { ...skill, curation_note: patch.note } : skill;
            });

      setManagedSkills(mergedSkills);
      return mergedSkills;
    },
    [],
  );

  const refreshManagedSkills = useCallback(async (): Promise<boolean> => {
    const reqSeq = ++skillsFetchSeqRef.current;
    let committed = false;
    try {
      const skills = await api.getManagedSkills();
      const merged = commitManagedSkillsSnapshot(reqSeq, skills);
      if (merged !== null) {
        setAppError(null);
      }
      committed = skillsCommittedSeqRef.current >= reqSeq;
    } catch (e) {
      console.error("Failed to load managed skills:", e);
      setTranslatedError("common.skills");
      committed = skillsCommittedSeqRef.current >= reqSeq;
    }
    // Managed skill changes affect project sync health badges
    refreshProjects();
    return committed;
  }, [commitManagedSkillsSnapshot, setTranslatedError, refreshProjects]);

  const refreshAppData = useCallback(async () => {
    setLoading(true);
    await Promise.all([refreshPresets(), refreshTools(), refreshManagedSkills(), refreshProjects()]);
    setLoading(false);
  }, [refreshManagedSkills, refreshProjects, refreshPresets, refreshTools]);

  const setViewedPresetId = useCallback((id: string) => {
    setViewedPresetIdState(id);
    try {
      localStorage.setItem(VIEWED_PRESET_LS_KEY, id);
    } catch {
      // localStorage may be unavailable; selection is still tracked in memory.
    }
  }, []);

  const handleApplyPresetToDefault = useCallback(
    async (id: string) => {
      await api.applyPresetToDefault(id);
      await Promise.all([refreshPresets(), refreshManagedSkills()]);
    },
    [refreshManagedSkills, refreshPresets]
  );

  // Resolve viewedPreset: persisted id > activePreset > first preset.
  // Persist whichever resolves so the next launch matches what the user saw.
  const viewedPreset = (() => {
    if (viewedPresetId) {
      const found = presets.find((s) => s.id === viewedPresetId);
      if (found) return found;
    }
    return activePreset ?? presets[0] ?? null;
  })();

  useEffect(() => {
    // Wait for a successful preset load before pruning a persisted ID so
    // startup's initial empty `presets` state never erases the user's saved selection (`CODEX-W9-W3-7`).
    if (!presetsLoaded) return;
    if (!viewedPreset) {
      if (viewedPresetId !== null && presets.length === 0) {
        setViewedPresetIdState(null);
        try {
          localStorage.removeItem(VIEWED_PRESET_LS_KEY);
        } catch {
          // ignore
        }
      }
      return;
    }
    if (viewedPreset.id !== viewedPresetId) {
      // Persist the resolved fallback so subsequent reads are stable.
      setViewedPresetIdState(viewedPreset.id);
      try {
        localStorage.setItem(VIEWED_PRESET_LS_KEY, viewedPreset.id);
      } catch {
        // ignore
      }
    }
  }, [presetsLoaded, presets.length, viewedPreset, viewedPresetId]);

  useEffect(() => {
    return onPresetBindingsChanged(() => {
      void refreshPresets();
    });
  }, [refreshPresets]);

  useEffect(() => {
    void refreshHermesUsageSignals();
  }, [managedSkills, refreshHermesUsageSignals]);

  useEffect(() => {
    return onCurationNotesChanged((detail) => {
      if (detail.scope !== "skill") return;
      if (detail.targetKey && detail.note !== undefined) {
        const atSeq = ++skillsFetchSeqRef.current;
        const nextNote = detail.note ?? null;
        pendingSkillNotePatchesRef.current.set(detail.targetKey, {
          note: nextNote,
          atSeq,
        });
        setManagedSkills((prev) =>
          prev.map((skill) =>
            skill.id === detail.targetKey
              ? { ...skill, curation_note: nextNote }
              : skill,
          ),
        );
      }
      void refreshManagedSkills();
    });
  }, [refreshManagedSkills]);

  useEffect(() => {
    async function init() {
      // Both events log performance.now() (ms since timeOrigin) so the
      // reader can compute duration as done - start. Keeping the unit
      // identical to the other frontend startup marks avoids ambiguity in
      // the log file (see codex review note on #153).
      api.logStartupEvent("refresh_app_data_start", performance.now()).catch(() => {});
      await refreshAppData();
      api.logStartupEvent("refresh_app_data_done", performance.now()).catch(() => {});
      // Apply saved text size on startup
      const savedSize = await api.getSettings("text_size").catch(() => null);
      if (savedSize) {
        applyTextSize(savedSize);
      }
    }
    init();
  }, [refreshAppData]);

  useEffect(() => {
    const unlistenPromise = listen("tray-open-updates", () => {
      setDetailSkillId(null);
      if (!window.location.pathname.endsWith("/my-skills")) {
        window.history.pushState(null, "", "/my-skills");
        window.dispatchEvent(new PopStateEvent("popstate"));
      }
    });

    return () => {
      unlistenPromise
        .then((unlisten) => unlisten())
        .catch((error) => {
          console.error("Failed to unlisten tray-open-updates:", error);
        });
    };
  }, []);

  useEffect(() => {
    let refreshTimer: ReturnType<typeof setTimeout> | null = null;

    const unlistenPromise = listen("app-files-changed", () => {
      if (refreshTimer) {
        clearTimeout(refreshTimer);
      }
      refreshTimer = setTimeout(() => {
        refreshAppData().catch((error) => {
          console.error("Failed to refresh after filesystem change:", error);
        });
      }, 500);
    });

    return () => {
      if (refreshTimer) {
        clearTimeout(refreshTimer);
      }
      unlistenPromise
        .then((unlisten) => unlisten())
        .catch((error) => {
          console.error("Failed to unlisten app-files-changed:", error);
        });
    };
  }, [refreshAppData]);

  const notifyUpdatableSkills = useCallback((skills: ManagedSkill[]) => {
    const updatable = skills
      .filter((s) => s.update_status === "update_available")
      .sort((a, b) => a.id.localeCompare(b.id));

    if (updatable.length === 0) {
      lastUpdateNotificationRef.current = null;
      toast.dismiss(SKILL_UPDATE_TOAST_ID);
      return;
    }

    const notificationSignature = updatable.map((skill) => skill.id).join("|");
    if (lastUpdateNotificationRef.current === notificationSignature) {
      return;
    }

    lastUpdateNotificationRef.current = notificationSignature;
    toast.info(
      i18n.t("mySkills.updateNotification", { count: updatable.length }),
      {
        id: SKILL_UPDATE_TOAST_ID,
        duration: 8000,
        action: {
          label: i18n.t("mySkills.viewUpdates"),
          onClick: () => {
            setDetailSkillId(null);
            if (!window.location.pathname.endsWith("/my-skills")) {
              window.history.pushState(null, "", "/my-skills");
              window.dispatchEvent(new PopStateEvent("popstate"));
            }
          },
        },
      }
    );
  }, []);

  const refreshAppUpdate = useCallback(async () => {
    const info = await api.checkAppUpdate();
    setAppUpdate(info);
    return info;
  }, []);

  // Check for a newer app version on startup. This only ever *notifies* — the
  // download and install stay behind the button in Settings, so the user
  // decides whether to take an update. Deliberately unlike the skill
  // auto-update above, which has an opt-in "apply automatically" setting.
  //
  // Failures are logged, never toasted: this runs unprompted on every launch,
  // and users who cannot reach GitHub would otherwise get an error every time
  // they open the app.
  //
  // The ref makes it once per process, not once per `loading` edge:
  // `refreshAppData` flips `loading` on every call, and a file-change event or
  // a manual reload would otherwise re-hit the GitHub API and re-raise the
  // toast. An in-flight guard would not be enough — it only blocks overlap.
  //
  // Set inside the timer, not before it: `loading` flipping back to true within
  // the delay (the file watcher emits a change event as it builds its initial
  // watch set) tears this effect down and clears the pending timer, and marking
  // it done up front would skip the check for the rest of the session.
  useEffect(() => {
    if (loading || appUpdateCheckedRef.current) return;
    const timer = setTimeout(() => {
      appUpdateCheckedRef.current = true;
      refreshAppUpdate()
        .then((info) => {
          if (!info.has_update) return;
          toast.info(
            i18n.t("settings.updateAvailable", { version: info.latest_version }),
            {
              id: APP_UPDATE_TOAST_ID,
              duration: 8000,
              action: {
                label: i18n.t("settings.viewUpdate"),
                onClick: () => {
                  if (!window.location.pathname.endsWith("/settings")) {
                    window.history.pushState(null, "", "/settings");
                    window.dispatchEvent(new PopStateEvent("popstate"));
                  }
                },
              },
            }
          );
        })
        .catch((err) => {
          console.error("Startup app update check failed:", err);
        });
    }, 3000);
    return () => clearTimeout(timer);
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [loading]);

  // Check skill updates on startup (non-blocking, silent). When the user has
  // opted in via the Settings toggle, also apply any available updates.
  //
  // Once per process, like the app update check above, and for the same
  // reason: `refreshAppData` flips `loading` on every file-change event. The
  // old in-flight guard only blocked overlap, so a busy watcher re-ran the
  // whole check-and-update round back to back for hours, and its toasts piled
  // up while the window was hidden (sonner pauses their timers then).
  useEffect(() => {
    if (loading || managedSkills.length === 0 || skillUpdateCheckedRef.current) return;
    const hasGitSkills = managedSkills.some(
      (s) => s.source_type === "git" || s.source_type === "skillssh"
    );
    if (!hasGitSkills) return;

    // Delay to avoid slowing down initial render
    const timer = setTimeout(() => {
      skillUpdateCheckedRef.current = true;
      (async () => {
        try {
          await api.checkAllSkillUpdates(false);
          let reqSeq = ++skillsFetchSeqRef.current;
          let skills = await api.getManagedSkills();

          const autoUpdate = await api
            .getSettings("auto_update_apply")
            .catch(() => null);
          if (autoUpdate === "on") {
            const ids = skills
              .filter(
                (s) =>
                  s.update_status === "update_available" &&
                  (s.source_type === "git" || s.source_type === "skillssh")
              )
              .map((s) => s.id);
            if (ids.length > 0) {
              const result = await api.batchUpdateSkills(ids);
              reqSeq = ++skillsFetchSeqRef.current;
              skills = await api.getManagedSkills();
              if (result.refreshed > 0) {
                toast.success(
                  i18n.t("mySkills.autoUpdated", { count: result.refreshed }),
                  { id: AUTO_UPDATED_TOAST_ID }
                );
              }
              // Held back rather than applied: updating would have removed
              // files the new version does not have, or replaced local edits
              // (sm-69q.4), and nobody was here to ask.
              if (result.held_back.length > 0) {
                toast.warning(
                  i18n.t("mySkills.batchHeldBack", {
                    count: result.held_back.length,
                    names: result.held_back.slice(0, 3).join("、"),
                  }),
                  { id: AUTO_UPDATE_HELD_BACK_TOAST_ID }
                );
              }
              if (result.failed.length > 0) {
                console.warn("Auto-update failures:", result.failed);
                toast.error(
                  i18n.t("mySkills.autoUpdateFailed", {
                    count: result.failed.length,
                  }),
                  {
                    id: AUTO_UPDATE_FAILED_TOAST_ID,
                    description: result.failed.slice(0, 3).join("; "),
                  }
                );
              }
            }
          }

          const committed = commitManagedSkillsSnapshot(reqSeq, skills);
          if (committed) {
            notifyUpdatableSkills(committed);
          }
          api.setSettings("auto_update_last_run_at", new Date().toISOString())
            .catch(() => {});
        } catch (err) {
          // Startup round is non-blocking and does not toast on failure, but
          // log so a broken check/update is still diagnosable.
          console.error("Startup skill update round failed:", err);
        }
      })();
    }, 3000);
    return () => clearTimeout(timer);
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [loading]);

  // Refresh after a background auto-update round (Rust scheduler) or the
  // tray "check for updates" action finishes.
  useEffect(() => {
    const unlistenPromise = listen("skills-auto-updated", async () => {
      const reqSeq = ++skillsFetchSeqRef.current;
      try {
        const skills = await api.getManagedSkills();
        const committed = commitManagedSkillsSnapshot(reqSeq, skills);
        if (committed) {
          notifyUpdatableSkills(committed);
        }
      } catch (error) {
        console.error("Failed to refresh after skills-auto-updated:", error);
      }
    });
    return () => {
      unlistenPromise
        .then((unlisten) => unlisten())
        .catch((error) => {
          console.error("Failed to unlisten skills-auto-updated:", error);
        });
    };
  }, [commitManagedSkillsSnapshot, notifyUpdatableSkills]);

  return (
    <AppContext.Provider
      value={{
        presets,
        activePreset,
        viewedPreset,
        tools,
        managedSkills,
        projects,
        hermesUsageSignals,
        loading,
        appError,
        helpOpen,
        detailSkillId,
        appUpdate,
        refreshAppUpdate,
        refreshAppData,
        refreshPresets,
        refreshTools,
        refreshManagedSkills,
        refreshProjects,
        refreshHermesUsageSignals,
        setViewedPresetId,
        applyPresetToDefault: handleApplyPresetToDefault,
        clearAppError: () => setAppError(null),
        openHelp: () => setHelpOpen(true),
        closeHelp: () => setHelpOpen(false),
        openSkillDetailById: (skillId: string) => setDetailSkillId(skillId),
        closeSkillDetail: () => setDetailSkillId(null),
        ...evaluation,
      }}
    >
      {children}
    </AppContext.Provider>
  );
}

export function useApp() {
  const ctx = useContext(AppContext);
  if (!ctx) throw new Error("useApp must be used within AppProvider");
  return ctx;
}

/** For leaf components that can also render outside the provider (tests, isolated views). */
export function useOptionalApp() {
  return useContext(AppContext);
}
