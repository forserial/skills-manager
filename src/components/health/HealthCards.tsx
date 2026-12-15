import type { ReactNode } from "react";
import { CloudUpload, ExternalLink, Network, Timer } from "lucide-react";
import { useTranslation } from "react-i18next";
import { cn } from "../../utils";
import type { AutomaticRounds, BackupHealth, RemoteHealth, RoundCounts } from "../../lib/healthApi";
import { BUTTON_CLASS, formatTime } from "./format";

function Card({ icon: Icon, title, tone, children }: {
  icon: typeof CloudUpload;
  title: string;
  tone?: string;
  children: ReactNode;
}) {
  return (
    <section className={cn("app-panel border p-4", tone ?? "border-border")}>
      <div className="mb-2 flex items-center gap-2">
        <Icon className="h-4 w-4 text-muted" />
        <h2 className="text-[14px] font-semibold text-secondary">{title}</h2>
      </div>
      {children}
    </section>
  );
}

/** One label and value; nothing when there is no value. */
function Fact({ label, value }: { label: string; value: ReactNode }) {
  if (value === null || value === undefined || value === "") return null;
  return (
    <div className="min-w-0">
      <dt className="text-faint">{label}</dt>
      <dd className="break-words text-secondary">{value}</dd>
    </div>
  );
}

function ErrorText({ children }: { children: ReactNode }) {
  return (
    <p className="mt-2 break-words rounded-md border border-border-subtle bg-surface px-2.5 py-1.5 font-mono text-[12px] text-secondary">
      {children}
    </p>
  );
}

export function BackupCard({ backup, onOpenBackup }: { backup: BackupHealth; onOpenBackup: () => void }) {
  const { t } = useTranslation();
  const credential = backup.credential_source
    ? t(`backup.credential.${backup.credential_source}`) +
      (backup.last_contact_succeeded === false ? ` · ${t("backup.credential.failed")}` : "")
    : null;
  const waiting = backup.commits_waiting === null ? t("health.backup.unknown") : String(backup.commits_waiting);
  return (
    <Card
      icon={CloudUpload}
      title={t("health.backup.title")}
      tone={backup.needs_owner ? "border-red-500/40 bg-red-500/10" : undefined}
    >
      <p className="text-[13px] font-medium text-primary">
        {t(`health.backup.status.${backup.status}`, { defaultValue: backup.status })}
      </p>
      {!backup.configured && backup.status === "no_remote" && (
        <p className="text-[12px] text-muted">{t("health.backup.notConfigured")}</p>
      )}
      <dl className="mt-2 grid gap-2 text-[12px] sm:grid-cols-2">
        <Fact label={t("backup.connection.repository")} value={backup.remote_url && <span className="font-mono">{backup.remote_url}</span>} />
        <Fact label={t("backup.connection.branch")} value={backup.branch && <span className="font-mono">{backup.branch}</span>} />
        <Fact label={t("health.backup.lastPush")} value={backup.last_successful_push && formatTime(backup.last_successful_push)} />
        <Fact label={t("health.backup.lastFailure")} value={backup.last_failed_push && formatTime(backup.last_failed_push)} />
        <Fact label={t("health.backup.waiting")} value={backup.configured ? waiting : null} />
        <Fact label={t("backup.credential.label")} value={credential} />
        <Fact
          label={t("health.backup.credentialOrder")}
          value={backup.configured && backup.prefer_stored_token ? t("health.backup.storedTokenFirst") : null}
        />
      </dl>
      {backup.last_error && <ErrorText>{backup.last_error}</ErrorText>}
      {backup.fetch_error && (
        <div className="mt-2 text-[12px]">
          <p className="text-faint">{t("health.backup.fetchFailed")}</p>
          <ErrorText>{backup.fetch_error}</ErrorText>
        </div>
      )}
      <button type="button" onClick={onOpenBackup} className={cn(BUTTON_CLASS, "mt-3")}>
        <ExternalLink className="h-3.5 w-3.5" />
        {t("health.actions.openBackup")}
      </button>
    </Card>
  );
}

const BACKUP_ROLE_LABELS: Record<RemoteHealth["role"], string> = {
  fetch: "health.remotes.backupFetch",
  push: "health.remotes.backupPush",
  fetch_and_push: "health.remotes.backup",
};

export function RemotesCard({ remotes }: { remotes: RemoteHealth[] }) {
  const { t } = useTranslation();
  return (
    <Card icon={Network} title={t("health.remotes.title")}>
      {remotes.length === 0 ? (
        <p className="text-[13px] text-muted">{t("health.remotes.none")}</p>
      ) : (
        <ul className="space-y-2">
          {remotes.map((remote) => (
            <li key={`${remote.scope}:${remote.key}`} className="rounded-md border border-border-subtle bg-bg-secondary px-3 py-2 text-[12px]">
              <div className="truncate font-mono text-[13px] text-primary" title={remote.url}>{remote.url}</div>
              <div className="text-muted">
                {remote.scope === "backup"
                  ? t(BACKUP_ROLE_LABELS[remote.role])
                  : t("health.remotes.source", { count: remote.skill_count })}
              </div>
              <div className="text-secondary">
                {remote.last_successful_contact
                  ? t("health.remotes.lastContact", { time: formatTime(remote.last_successful_contact) })
                  : t("health.remotes.neverContacted")}
                {remote.credential_source && ` · ${t(`backup.credential.${remote.credential_source}`)}`}
              </div>
              {remote.consecutive_failures > 0 && (
                <div className="text-amber-700 dark:text-amber-300">
                  {t("health.remotes.failures", { count: remote.consecutive_failures })}
                  {remote.retry_after && ` · ${t("health.remotes.waitUntil", { time: formatTime(remote.retry_after) })}`}
                </div>
              )}
            </li>
          ))}
        </ul>
      )}
    </Card>
  );
}

const ROUND_COUNTS: (keyof RoundCounts)[] = [
  "checked",
  "available",
  "updated",
  "unchanged",
  "held_back",
  "pinned",
  "skipped_held",
  "skipped_backoff",
  "probed",
  "source_gone",
  "source_unreachable",
  "failed",
];

export function RoundsCard({ rounds }: { rounds: AutomaticRounds }) {
  const { t } = useTranslation();
  const setting = rounds.interval_secs === null
    ? t("health.rounds.off")
    : `${t("health.rounds.every", { hours: Math.round(rounds.interval_secs / 3600) })} · ${
        rounds.applies_updates ? t("health.rounds.applying") : t("health.rounds.checkingOnly")
      }`;
  const lastRound = rounds.last_round;
  return (
    <Card icon={Timer} title={t("health.rounds.title")}>
      <p className="text-[13px] font-medium text-primary">{setting}</p>
      <p className="text-[12px] text-muted">
        {lastRound
          ? t("health.rounds.lastRound", { time: formatTime(lastRound.finished_at) })
          : t("health.rounds.noRound")}
      </p>
      {rounds.next_due_at && (
        <p className="text-[12px] text-muted">{t("health.rounds.nextDue", { time: formatTime(rounds.next_due_at) })}</p>
      )}
      {rounds.repositories_backing_off > 0 && (
        <p className="text-[12px] text-amber-700 dark:text-amber-300">
          {t("health.rounds.backingOff", { count: rounds.repositories_backing_off })}
        </p>
      )}
      {lastRound && (
        <dl className="mt-2 grid grid-cols-3 gap-2 text-[12px]">
          {ROUND_COUNTS.map((name) => (
            <div key={name} className="rounded-md border border-border-subtle bg-bg-secondary px-2 py-1">
              <dt className="text-faint">{t(`health.rounds.counts.${name}`)}</dt>
              <dd className="font-semibold text-primary">{lastRound.counts[name]}</dd>
            </div>
          ))}
        </dl>
      )}
    </Card>
  );
}
