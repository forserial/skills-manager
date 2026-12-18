import { useEffect, useId, useState, type FormEvent } from "react";
import { Loader2, Plus, X } from "lucide-react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { getErrorMessage } from "../../lib/error";
import {
  isWslUncPath,
  registerAgentInstanceTarget,
  type DeploymentTargetRecord,
} from "../../lib/targetSyncApi";

interface AddInstanceDialogProps {
  open: boolean;
  defaultAgentKey?: string;
  onClose: () => void;
  onRegistered: (target: DeploymentTargetRecord) => Promise<void> | void;
}

export function AddInstanceDialog({
  open,
  defaultAgentKey = "hermes",
  onClose,
  onRegistered,
}: AddInstanceDialogProps) {
  const { t } = useTranslation();
  const titleId = useId();

  const [agentKey, setAgentKey] = useState(defaultAgentKey);
  const [instanceName, setInstanceName] = useState("");
  const [skillsDir, setSkillsDir] = useState("");
  const [displayName, setDisplayName] = useState("");
  const [syncMode, setSyncMode] = useState<"" | "copy" | "symlink">("");
  const [submitting, setSubmitting] = useState(false);
  const [formError, setFormError] = useState<string | null>(null);

  useEffect(() => {
    if (!open) return;
    setAgentKey(defaultAgentKey);
    setInstanceName("");
    setSkillsDir("");
    setDisplayName("");
    setSyncMode("");
    setFormError(null);
  }, [open, defaultAgentKey]);

  useEffect(() => {
    if (!open) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape" && !submitting) {
        event.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [open, submitting, onClose]);

  if (!open) return null;

  const isWsl = isWslUncPath(skillsDir);

  const handleSubmit = async (event: FormEvent) => {
    event.preventDefault();
    const cleanAgent = agentKey.trim();
    const cleanInstance = instanceName.trim();
    const cleanSkillsDir = skillsDir.trim();
    if (!cleanAgent || !cleanInstance || !cleanSkillsDir) {
      setFormError(
        t("workspaceInstances.addForm.requiredError", {
          defaultValue: "Agent key, instance name, and skills directory are required.",
        })
      );
      return;
    }

    const cleanDisplay = displayName.trim() || `${cleanAgent} (${cleanInstance})`;
    setSubmitting(true);
    setFormError(null);
    try {
      const target = await registerAgentInstanceTarget({
        agentKey: cleanAgent,
        instanceKey: cleanInstance,
        displayName: cleanDisplay,
        skillsDir: cleanSkillsDir,
        recursiveScan: cleanAgent === "hermes" ? true : null,
        syncModeOverride: isWsl ? "copy" : syncMode || null,
      });
      toast.success(
        t("workspaceInstances.addForm.addedToast", {
          defaultValue: "Registered instance {{name}}",
          name: target.display_name,
        })
      );
      await onRegistered(target);
      onClose();
    } catch (error) {
      setFormError(getErrorMessage(error, t("common.error")));
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div
      role="dialog"
      aria-modal="true"
      aria-labelledby={titleId}
      className="fixed inset-0 z-50 flex items-center justify-center p-4"
    >
      <div
        className="absolute inset-0 bg-black/70 backdrop-blur-sm"
        onClick={() => {
          if (!submitting) onClose();
        }}
      />
      <div className="relative flex max-h-[calc(85vh/var(--app-scale))] w-full max-w-md flex-col rounded-xl border border-border bg-surface p-5 shadow-2xl">
        <div className="mb-4 flex items-center justify-between gap-2">
          <h2 id={titleId} className="text-[14px] font-semibold text-primary">
            {t("workspaceInstances.addForm.title", {
              defaultValue: "Add Instance / WSL Path",
            })}
          </h2>
          <button
            type="button"
            onClick={onClose}
            disabled={submitting}
            aria-label={t("common.close")}
            className="rounded-md p-1 text-muted transition-colors hover:text-secondary disabled:opacity-50"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <form onSubmit={handleSubmit} className="space-y-3.5 overflow-y-auto">
          <div>
            <label
              htmlFor="instance-agent-key"
              className="mb-1 block text-[12px] font-medium text-secondary"
            >
              {t("workspaceInstances.addForm.agentKey", { defaultValue: "Agent key" })}
            </label>
            <input
              id="instance-agent-key"
              type="text"
              value={agentKey}
              onChange={(e) => setAgentKey(e.target.value)}
              placeholder="hermes"
              disabled={submitting}
              className="app-input w-full font-mono text-[12px]"
              autoCapitalize="none"
              autoCorrect="off"
              spellCheck={false}
            />
          </div>

          <div>
            <label
              htmlFor="instance-name"
              className="mb-1 block text-[12px] font-medium text-secondary"
            >
              {t("workspaceInstances.addForm.instanceName", { defaultValue: "Instance name" })}
            </label>
            <input
              id="instance-name"
              type="text"
              value={instanceName}
              onChange={(e) => setInstanceName(e.target.value)}
              placeholder="wsl:openclaw"
              disabled={submitting}
              className="app-input w-full font-mono text-[12px]"
              autoCapitalize="none"
              autoCorrect="off"
              spellCheck={false}
            />
          </div>

          <div>
            <label
              htmlFor="instance-skills-dir"
              className="mb-1 block text-[12px] font-medium text-secondary"
            >
              {t("workspaceInstances.addForm.skillsDir", { defaultValue: "Skills directory" })}
            </label>
            <input
              id="instance-skills-dir"
              type="text"
              value={skillsDir}
              onChange={(e) => setSkillsDir(e.target.value)}
              placeholder="\\wsl.localhost\openclaw\home\openclaw\.hermes\skills"
              disabled={submitting}
              className="app-input w-full font-mono text-[12px]"
              autoCapitalize="none"
              autoCorrect="off"
              spellCheck={false}
            />
            {isWsl && (
              <p className="mt-1 text-[11px] text-amber-700 dark:text-amber-300">
                {t("workspaceInstances.addForm.wslCopyHint", {
                  defaultValue:
                    "WSL UNC paths always use copy-safe sync mode and are never probed while stopped.",
                })}
              </p>
            )}
          </div>

          <div>
            <label
              htmlFor="instance-display-name"
              className="mb-1 block text-[12px] font-medium text-secondary"
            >
              {t("workspaceInstances.addForm.displayName", {
                defaultValue: "Display name (optional)",
              })}
            </label>
            <input
              id="instance-display-name"
              type="text"
              value={displayName}
              onChange={(e) => setDisplayName(e.target.value)}
              placeholder="Hermes (WSL openclaw)"
              disabled={submitting}
              className="app-input w-full text-[13px]"
            />
          </div>

          <div>
            <label
              htmlFor="instance-sync-mode"
              className="mb-1 block text-[12px] font-medium text-secondary"
            >
              {t("workspaceInstances.addForm.syncMode", { defaultValue: "Sync mode" })}
            </label>
            <select
              id="instance-sync-mode"
              value={isWsl ? "copy" : syncMode}
              disabled={submitting || isWsl}
              onChange={(e) => setSyncMode(e.target.value as "" | "copy" | "symlink")}
              className="app-input w-full py-0 text-[13px]"
            >
              <option value="">
                {t("workspaceInstances.addForm.syncModeDefault", {
                  defaultValue: "Default (copy-safe for Hermes)",
                })}
              </option>
              <option value="copy">
                {t("workspaceInstances.addForm.syncModeCopy", { defaultValue: "Copy" })}
              </option>
              <option value="symlink">
                {t("workspaceInstances.addForm.syncModeSymlink", { defaultValue: "Symlink" })}
              </option>
            </select>
          </div>

          {formError && (
            <p className="rounded-lg border border-red-500/40 bg-red-500/10 px-3 py-2 text-[12px] text-red-600 dark:text-red-400">
              {formError}
            </p>
          )}

          <div className="flex justify-end gap-2 pt-2">
            <button
              type="button"
              onClick={onClose}
              disabled={submitting}
              className="app-button-secondary py-2"
            >
              {t("common.cancel")}
            </button>
            <button
              type="submit"
              disabled={submitting}
              className="app-button-primary py-2"
            >
              {submitting ? (
                <Loader2 className="h-3.5 w-3.5 animate-spin" />
              ) : (
                <Plus className="h-3.5 w-3.5" />
              )}
              {t("workspaceInstances.addForm.submit", { defaultValue: "Add Instance" })}
            </button>
          </div>
        </form>
      </div>
    </div>
  );
}
