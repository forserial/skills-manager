import { useCallback, useEffect, useState } from "react";
import { AlertTriangle, CheckCircle2, Loader2, RefreshCw, Stethoscope } from "lucide-react";
import { useTranslation } from "react-i18next";
import { useNavigate } from "react-router-dom";
import { toast } from "sonner";
import { useApp } from "../context/AppContext";
import { getErrorMessage } from "../lib/error";
import { checkHealth, getHealthReport, type HealthReport, type SkillState } from "../lib/healthApi";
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

  const load = useCallback(async () => {
    try {
      setReport(await getHealthReport());
      setLoadError(null);
    } catch (error) {
      setLoadError(getErrorMessage(error, ""));
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const check = async () => {
    setChecking(true);
    try {
      setReport(await checkHealth());
      setLoadError(null);
    } catch (error) {
      toast.error(getErrorMessage(error, t("health.checkFailed")));
    } finally {
      setChecking(false);
    }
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
          <button type="button" onClick={() => void load()} disabled={checking} className={BUTTON_CLASS}>
            <RefreshCw className="h-3.5 w-3.5" />
            {t("settings.refresh")}
          </button>
          <button type="button" onClick={() => void check()} disabled={checking} className={BUTTON_CLASS}>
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
        <HealthPage report={report} onChanged={afterAction} onOpenBackup={() => navigate("/backup")} />
      )}
    </div>
  );
}

interface PageProps {
  report: HealthReport;
  onChanged: () => Promise<void>;
  onOpenBackup: () => void;
}

function HealthPage({ report, onChanged, onOpenBackup }: PageProps) {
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
            {updates.groups.length === 0 && (
              <p className="mt-2 text-[13px] text-muted">{t("health.updates.nothing")}</p>
            )}
            {updates.pinned_in_source_state.length > 0 && (
              <ul className="mt-3 space-y-0.5 text-[12px] text-muted">
                {updates.pinned_in_source_state.map((skill) => (
                  <li key={skill.id}>
                    {t("health.updates.pinnedBeside", {
                      name: skill.name,
                      state: t(`health.state.${skill.source_state}`),
                    })}
                  </li>
                ))}
              </ul>
            )}
          </section>
          {updates.groups.map((group) => (
            <OwnerGroupCard key={group.id} group={group} onChanged={onChanged} />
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
          <p className="text-[13px] text-muted">{t("health.allClearHint")}</p>
        </div>
      </section>
    );
  }
  const groups = report.updates.groups.length;
  return (
    <section className="app-panel flex items-start gap-3 border border-red-500/40 bg-red-500/10 p-4">
      <AlertTriangle className="mt-0.5 h-5 w-5 shrink-0 text-red-500" />
      <div>
        <h2 className="text-[14px] font-semibold text-primary">{t("health.needsOwner")}</h2>
        {groups > 0 && <p className="text-[13px] text-muted">{t("health.needsOwnerGroups", { count: groups })}</p>}
        {report.backup.needs_owner && <p className="text-[13px] text-muted">{t("health.needsOwnerBackup")}</p>}
      </div>
    </section>
  );
}
