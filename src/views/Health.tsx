import { useCallback, useEffect, useRef, useState } from "react";
import { AlertTriangle, CheckCircle2, Loader2, RefreshCw, Stethoscope } from "lucide-react";
import { useTranslation } from "react-i18next";
import { useNavigate } from "react-router-dom";
import { toast } from "sonner";
import { useApp } from "../context/AppContext";
import { getErrorMessage } from "../lib/error";
import {
  checkHealth,
  getHealthReport,
  type HealthReport,
  type LegacyAdoptionHealth,
  type SkillState,
} from "../lib/healthApi";
import { OwnerGroupCard } from "../components/health/OwnerGroupCard";
import { BackupCard, RemotesCard, RoundsCard } from "../components/health/HealthCards";
import { BUTTON_CLASS, formatTime } from "../components/health/format";

/** Whether anything needs the owner (sm-2eo.7): the report
 *  `skills-manager-cli health` prints, with the actions that fit each part. */
export function Health() {
  const { t } = useTranslation();
  const navigate = useNavigate();
  const { refreshManagedSkills } = useApp();
  const [report, setReport] = useState<HealthReport | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [checking, setChecking] = useState(false);
  // A group action and its reload are running. A check and an action never
  // overlap: a reload after the action would hide what only the check says.
  const [acting, setActing] = useState(false);
  const latestFetch = useRef(0);
  // A check is in flight. A ref and not `checking`: a load may come from a
  // callback made before the check began.
  const checkRunning = useRef(false);

  // Show what `fetchReport` answers, or `onFailure` its error, unless a later
  // load or check started meanwhile: an older answer never replaces a newer.
  const showLatest = useCallback(async (
    fetchReport: () => Promise<HealthReport>,
    onFailure: (error: unknown) => void
  ) => {
    const fetched = ++latestFetch.current;
    const isLatest = () => fetched === latestFetch.current;
    try {
      const next = await fetchReport();
      if (!isLatest()) return;
      setReport(next);
      setLoadError(null);
    } catch (error) {
      if (isLatest()) onFailure(error);
    }
  }, []);

  // No load replaces a check in flight: it would hide what only the check says.
  const load = useCallback(async () => {
    if (checkRunning.current) return;
    await showLatest(getHealthReport, (error) => setLoadError(getErrorMessage(error, "")));
  }, [showLatest]);

  useEffect(() => {
    void load();
  }, [load]);

  const check = async () => {
    checkRunning.current = true;
    setChecking(true);
    try {
      await showLatest(checkHealth, (error) => toast.error(getErrorMessage(error, t("health.checkFailed"))));
    } finally {
      checkRunning.current = false;
      setChecking(false);
    }
    // The check recorded what it found on each skill.
    await refreshManagedSkills();
  };

  const afterAction = async () => {
    await Promise.all([load(), refreshManagedSkills()]);
  };

  return (
    <div className="app-page">
      <div className="app-page-header flex items-center justify-between gap-3 pb-1 pr-2">
        <div>
          <h1 className="app-page-title">{t("health.title")}</h1>
          <p className="mt-1 text-[13px] text-muted">{t("health.subtitle")}</p>
        </div>
        <div className="flex gap-2">
          <button type="button" onClick={() => void load()} disabled={checking || acting} className={BUTTON_CLASS}>
            <RefreshCw className="h-3.5 w-3.5" />
            {t("settings.refresh")}
          </button>
          <button type="button" onClick={() => void check()} disabled={checking || acting} className={BUTTON_CLASS}>
            {checking ? <Loader2 className="h-3.5 w-3.5 animate-spin" /> : <Stethoscope className="h-3.5 w-3.5" />}
            {checking ? t("health.checking") : t("health.checkNow")}
          </button>
        </div>
      </div>

      {loadError !== null && (
        <section className="app-panel border border-red-500/40 bg-red-500/10 p-4 text-[13px] text-primary">
          {t("health.loadFailed")}
          {loadError && <span className="block font-mono text-[12px] text-secondary">{loadError}</span>}
        </section>
      )}

      {report === null ? (
        loadError === null && (
          <div className="flex items-center gap-2 text-[13px] text-muted">
            <Loader2 className="h-4 w-4 animate-spin" />
            {t("common.loading")}
          </div>
        )
      ) : (
        <HealthPage
          report={report}
          onChanged={afterAction}
          locked={checking || acting}
          onActing={setActing}
          onOpenBackup={() => navigate("/backup")}
        />
      )}
    </div>
  );
}

interface PageProps {
  report: HealthReport;
  onChanged: () => Promise<void>;
  /** A check or a group action is running: no group action starts. */
  locked: boolean;
  onActing: (acting: boolean) => void;
  onOpenBackup: () => void;
}

function HealthPage({ report, onChanged, locked, onActing, onOpenBackup }: PageProps) {
  const { t } = useTranslation();
  const { updates } = report;
  const counted = (Object.entries(updates.counts) as [SkillState, number][]).filter(([, count]) => count > 0);
  const source = report.checked ? "health.fromCheck" : "health.fromRecord";

  return (
    <div className="space-y-4">
      <Headline report={report} />
      <p className="text-[12px] text-faint">{t(source, { time: formatTime(report.generated_at) })}</p>

      <div className="grid gap-4 xl:grid-cols-[minmax(0,1fr)_340px]">
        <div className="space-y-4">
          {report.legacy_adoption && <LegacyAdoptionNotice legacy={report.legacy_adoption} />}
          <section className="app-panel border border-border p-4">
            <h2 className="text-[14px] font-semibold text-secondary">
              {t("health.updates.title")} · {t("health.updates.skillCount", { count: updates.total })}
            </h2>
            {counted.length > 0 && (
              <div className="mt-2 flex flex-wrap gap-1.5">
                {counted.map(([state, count]) => (
                  <span
                    key={state}
                    className="rounded-full border border-border-subtle bg-bg-secondary px-2.5 py-0.5 text-[11px] text-secondary"
                  >
                    {t(`health.state.${state}`)} {count}
                  </span>
                ))}
              </div>
            )}
            {updates.groups.length === 0 && updates.unrecorded_checks.length === 0 && (
              <p className="mt-2 text-[13px] text-muted">{t("health.updates.nothing")}</p>
            )}
            {updates.unrecorded_checks.length > 0 && (
              <div className="mt-3 rounded-md border border-amber-500/40 bg-amber-500/10 px-3 py-2 text-[12px]">
                <p className="font-medium text-primary">
                  {t("health.updates.unrecorded", { count: updates.unrecorded_checks.length })}
                </p>
                <ul className="mt-1 space-y-0.5 text-secondary">
                  {updates.unrecorded_checks.map((unrecorded) => (
                    <li key={unrecorded.id} className="break-words">
                      <span className="font-medium">{unrecorded.name}</span>
                      {": "}
                      <span className="font-mono">{unrecorded.error}</span>
                    </li>
                  ))}
                </ul>
              </div>
            )}
            {updates.pinned_in_source_state.length > 0 && (
              <ul className="mt-3 space-y-0.5 text-[12px] text-muted">
                {updates.pinned_in_source_state.map((skill) => (
                  <li key={skill.id}>
                    {t("health.updates.pinnedBeside", {
                      name: skill.name,
                      state: t(`health.state.${skill.source_state}`),
                    })}
                    {skill.suggested_sources?.map((suggestion) => (
                      <span key={suggestion.watch_id} className="block">
                        {t("health.updates.suggestion", { url: suggestion.git_url })}
                      </span>
                    ))}
                  </li>
                ))}
              </ul>
            )}
          </section>
          {updates.groups.map((group) => (
            <OwnerGroupCard key={group.id} group={group} onChanged={onChanged} locked={locked} onActing={onActing} />
          ))}
        </div>

        <div className="space-y-4">
          <BackupCard backup={report.backup} onOpenBackup={onOpenBackup} />
          <RemotesCard remotes={report.remotes} />
          <RoundsCard rounds={report.automatic_rounds} />
        </div>
      </div>
    </div>
  );
}

function Headline({ report }: { report: HealthReport }) {
  const { t } = useTranslation();
  if (!report.needs_owner) {
    return (
      <section className="app-panel flex items-start gap-3 border border-emerald-500/40 bg-emerald-500/10 p-4">
        <CheckCircle2 className="mt-0.5 h-5 w-5 shrink-0 text-emerald-600 dark:text-emerald-400" />
        <div>
          <h2 className="text-[14px] font-semibold text-primary">{t("health.allClear")}</h2>
          <p className="text-[13px] text-muted">
            {t(report.backup.configured ? "health.allClearHint" : "health.allClearHintNoBackup")}
          </p>
        </div>
      </section>
    );
  }
  const groups = report.updates.groups.length;
  const unrecorded = report.updates.unrecorded_checks.length;
  return (
    <section className="app-panel flex items-start gap-3 border border-red-500/40 bg-red-500/10 p-4">
      <AlertTriangle className="mt-0.5 h-5 w-5 shrink-0 text-red-500" />
      <div>
        <h2 className="text-[14px] font-semibold text-primary">{t("health.needsOwner")}</h2>
        {groups > 0 && <p className="text-[13px] text-muted">{t("health.needsOwnerGroups", { count: groups })}</p>}
        {unrecorded > 0 && (
          <p className="text-[13px] text-muted">{t("health.needsOwnerUnrecorded", { count: unrecorded })}</p>
        )}
        {report.backup.needs_owner && <p className="text-[13px] text-muted">{t("health.needsOwnerBackup")}</p>}
        {report.legacy_adoption && <p className="text-[13px] text-muted">{t("health.needsOwnerLegacy")}</p>}
      </div>
    </section>
  );
}

/** The old library, while taking it in is unfinished (sm-2eo.7). */
function LegacyAdoptionNotice({ legacy }: { legacy: LegacyAdoptionHealth }) {
  const { t } = useTranslation();
  return (
    <section className="app-panel border border-amber-500/40 bg-amber-500/10 p-4 text-[13px]">
      <h2 className="font-semibold text-primary break-words">
        {t("health.legacy.title", { path: legacy.legacy_root })}
      </h2>
      <p className="mt-1 text-muted">{t("health.legacy.hint")}</p>
      {legacy.skills_left.length > 0 && (
        <p className="mt-2 text-secondary break-words">
          {t("health.legacy.skillsLeft", { count: legacy.skills_left.length })}{" "}
          <span className="font-medium">{legacy.skills_left.join(", ")}</span>
        </p>
      )}
    </section>
  );
}
