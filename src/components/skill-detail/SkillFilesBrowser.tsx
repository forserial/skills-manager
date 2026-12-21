import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  AlertTriangle,
  Code2,
  Eye,
  FileCode2,
  FileText,
  FolderOpen,
  HardDrive,
  Loader2,
  RefreshCw,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import {
  listSkillFiles,
  readSkillFile,
  revealSkillFolder,
  type SkillFileContentDto,
  type SkillFileDto,
} from "../../lib/curationApi";
import { getErrorMessage } from "../../lib/error";
import { resolveRelativeSkillPath } from "../../lib/relativeLink";
import { cn } from "../../utils";
import { DetailEmptyState } from "../DetailPaper";
import { SkillMarkdown } from "../SkillMarkdown";

export interface SkillFilesBrowserProps {
  skillId: string;
  /** Optional relative path requested externally (e.g. clicking a relative link in Local tab). */
  requestedPath?: string | null;
  className?: string;
}

function isMarkdownPath(path: string): boolean {
  return /\.(?:md|markdown|mdx)$/i.test(path);
}

function formatByteSize(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) return "0 B";
  if (bytes < 1024) return `${bytes} B`;
  const kb = bytes / 1024;
  if (kb < 1024) return `${kb.toFixed(kb >= 100 ? 0 : 1)} KB`;
  const mb = kb / 1024;
  return `${mb.toFixed(mb >= 100 ? 0 : 1)} MB`;
}

function pickDefaultFile(
  files: readonly SkillFileDto[],
  preferredPath?: string | null,
): string | null {
  if (files.length === 0) return null;
  if (preferredPath && files.some((f) => f.relative_path === preferredPath)) {
    return preferredPath;
  }
  const exactSkillMd = files.find((f) => f.relative_path === "SKILL.md");
  if (exactSkillMd) return exactSkillMd.relative_path;
  const caseInsensitiveSkillMd = files.find(
    (f) => f.relative_path.toLowerCase() === "skill.md",
  );
  if (caseInsensitiveSkillMd) return caseInsensitiveSkillMd.relative_path;
  return files[0].relative_path;
}

export function SkillFilesBrowser({
  skillId,
  requestedPath = null,
  className,
}: SkillFilesBrowserProps) {
  const { t } = useTranslation();
  const [files, setFiles] = useState<SkillFileDto[]>([]);
  const [listLoading, setListLoading] = useState(true);
  const [listError, setListError] = useState<string | null>(null);
  const [selectedPath, setSelectedPath] = useState<string | null>(null);

  const [fileContent, setFileContent] = useState<SkillFileContentDto | null>(null);
  const [fileLoading, setFileLoading] = useState(false);
  const [fileError, setFileError] = useState<string | null>(null);
  const [viewMode, setViewMode] = useState<"preview" | "raw">("preview");

  const [revealing, setRevealing] = useState(false);
  const [revealError, setRevealError] = useState<string | null>(null);

  const listReqSeqRef = useRef(0);
  const fileReqSeqRef = useRef(0);
  const selectedPathRef = useRef<string | null>(null);
  const activeSkillIdRef = useRef(skillId);
  const tRef = useRef(t);

  selectedPathRef.current = selectedPath;
  activeSkillIdRef.current = skillId;
  tRef.current = t;

  const filePathSet = useMemo(
    () => new Set(files.map((file) => file.relative_path)),
    [files],
  );

  const loadFiles = useCallback(
    async (preserveSelection: boolean) => {
      const reqId = ++listReqSeqRef.current;
      const reqSkillId = skillId;
      setListLoading(true);
      setListError(null);
      if (!preserveSelection) {
        setFiles([]);
        setSelectedPath(null);
        setFileContent(null);
        setFileError(null);
      }

      try {
        const enumerated = await listSkillFiles(reqSkillId);
        if (reqId !== listReqSeqRef.current || activeSkillIdRef.current !== reqSkillId) {
          return;
        }
        setFiles(enumerated);
        const preferred = preserveSelection
          ? selectedPathRef.current
          : requestedPath ?? null;
        setSelectedPath(pickDefaultFile(enumerated, preferred));
      } catch (err) {
        if (reqId !== listReqSeqRef.current || activeSkillIdRef.current !== reqSkillId) {
          return;
        }
        setFiles([]);
        setSelectedPath(null);
        setListError(
          getErrorMessage(
            err,
            tRef.current("skillFiles.listFailed", {
              defaultValue: "Failed to list skill files.",
            }),
          ),
        );
      } finally {
        if (reqId === listReqSeqRef.current && activeSkillIdRef.current === reqSkillId) {
          setListLoading(false);
        }
      }
    },
    [skillId, requestedPath],
  );

  // Reset and load enumeration whenever skillId changes.
  useEffect(() => {
    setRevealError(null);
    void loadFiles(false);
  }, [skillId, loadFiles]);

  // Honor external path jumps (e.g., clicking a relative link in the Local tab).
  useEffect(() => {
    if (requestedPath && filePathSet.has(requestedPath)) {
      setSelectedPath(requestedPath);
      setViewMode("preview");
    }
  }, [requestedPath, filePathSet]);

  // Load selected file content with per-file generation guard against rapid clicks.
  useEffect(() => {
    const reqId = ++fileReqSeqRef.current;
    const reqSkillId = skillId;
    const targetPath = selectedPath;

    if (!targetPath) {
      setFileContent(null);
      setFileError(null);
      setFileLoading(false);
      return;
    }

    setFileLoading(true);
    setFileError(null);
    setFileContent(null);

    readSkillFile(reqSkillId, targetPath)
      .then((content) => {
        if (reqId !== fileReqSeqRef.current || activeSkillIdRef.current !== reqSkillId) {
          return;
        }
        setFileContent(content);
      })
      .catch((err) => {
        if (reqId !== fileReqSeqRef.current || activeSkillIdRef.current !== reqSkillId) {
          return;
        }
        setFileContent(null);
        setFileError(
          getErrorMessage(
            err,
            tRef.current("skillFiles.readFailed", {
              defaultValue: "Failed to read file.",
            }),
          ),
        );
      })
      .finally(() => {
        if (reqId === fileReqSeqRef.current && activeSkillIdRef.current === reqSkillId) {
          setFileLoading(false);
        }
      });
  }, [skillId, selectedPath]);

  const handleRevealFolder = async () => {
    if (revealing) return;
    const reqSkillId = skillId;
    setRevealing(true);
    setRevealError(null);
    try {
      await revealSkillFolder(reqSkillId);
    } catch (err) {
      if (activeSkillIdRef.current !== reqSkillId) return;
      setRevealError(
        getErrorMessage(
          err,
          t("skillFiles.revealFailed", { defaultValue: "Failed to open folder." }),
        ),
      );
    } finally {
      if (activeSkillIdRef.current === reqSkillId) {
        setRevealing(false);
      }
    }
  };

  const handleRelativeLinkClick = useCallback(
    (href: string): boolean => {
      if (!selectedPath) return false;
      const resolved = resolveRelativeSkillPath(selectedPath, href);
      if (!resolved) return false;
      if (!filePathSet.has(resolved.path)) return false;
      setSelectedPath(resolved.path);
      setViewMode("preview");
      return true;
    },
    [selectedPath, filePathSet],
  );

  const selectedIsMarkdown = selectedPath ? isMarkdownPath(selectedPath) : false;
  const activeContent =
    fileContent && fileContent.relative_path === selectedPath ? fileContent : null;

  return (
    <div
      data-testid="skill-files-browser"
      className={cn(
        "overflow-hidden rounded-xl border border-border-subtle bg-surface",
        className,
      )}
    >
      {/* Toolbar */}
      <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border-subtle px-4 py-2.5">
        <div className="flex min-w-0 items-center gap-2">
          <span className="text-[12px] font-medium text-secondary">
            {t("skillFiles.count", {
              defaultValue: "{{count}} files",
              count: files.length,
            })}
          </span>
          {selectedPath && (
            <span
              data-testid="skill-files-active-path"
              className="truncate font-mono text-[12px] text-muted"
              title={selectedPath}
            >
              {selectedPath}
            </span>
          )}
        </div>
        <div className="flex shrink-0 items-center gap-1.5">
          {selectedIsMarkdown && activeContent?.content_kind === "text" && (
            <div className="app-segmented">
              <button
                type="button"
                onClick={() => setViewMode("preview")}
                aria-pressed={viewMode === "preview"}
                className={cn(
                  "app-segmented-button inline-flex items-center gap-1 py-1 text-[11px]",
                  viewMode === "preview" && "app-segmented-button-active",
                )}
              >
                <Eye className="h-3 w-3" aria-hidden="true" />
                {t("skillFiles.preview", { defaultValue: "Preview" })}
              </button>
              <button
                type="button"
                onClick={() => setViewMode("raw")}
                aria-pressed={viewMode === "raw"}
                className={cn(
                  "app-segmented-button inline-flex items-center gap-1 py-1 text-[11px]",
                  viewMode === "raw" && "app-segmented-button-active",
                )}
              >
                <Code2 className="h-3 w-3" aria-hidden="true" />
                {t("skillFiles.raw", { defaultValue: "Raw" })}
              </button>
            </div>
          )}
          <button
            type="button"
            onClick={() => void loadFiles(true)}
            disabled={listLoading}
            aria-label={t("skillFiles.refresh", { defaultValue: "Refresh files" })}
            className="inline-flex items-center gap-1 rounded-md border border-border-subtle px-2 py-1 text-[12px] text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
          >
            <RefreshCw
              className={cn("h-3.5 w-3.5", listLoading && "animate-spin")}
              aria-hidden="true"
            />
          </button>
          <button
            type="button"
            onClick={() => void handleRevealFolder()}
            disabled={revealing}
            data-testid="skill-files-reveal-btn"
            className="inline-flex items-center gap-1.5 rounded-md border border-border-subtle px-2.5 py-1 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
          >
            <FolderOpen className="h-3.5 w-3.5" aria-hidden="true" />
            {t("skillFiles.revealFolder", { defaultValue: "Reveal Folder" })}
          </button>
        </div>
      </div>

      {revealError && (
        <div
          role="alert"
          data-testid="skill-files-reveal-error"
          className="border-b border-red-500/20 bg-red-500/10 px-4 py-2 text-[12px] text-red-600 dark:text-red-400"
        >
          {revealError}
        </div>
      )}

      {listLoading && files.length === 0 ? (
        <DetailEmptyState
          loading
          text={t("skillFiles.loading", { defaultValue: "Loading skill files…" })}
        />
      ) : listError ? (
        <div className="px-4 py-8 text-center" role="alert">
          <AlertTriangle
            className="mx-auto mb-2 h-5 w-5 text-amber-600 dark:text-amber-400"
            aria-hidden="true"
          />
          <p className="text-[13px] text-secondary">{listError}</p>
        </div>
      ) : files.length === 0 ? (
        <DetailEmptyState
          icon={FileText}
          text={t("skillFiles.empty", { defaultValue: "No files found in this skill directory." })}
        />
      ) : (
        <div className="grid min-h-[340px] grid-cols-1 md:grid-cols-[220px_minmax(0,1fr)]">
          {/* File list */}
          <nav
            aria-label={t("skillFiles.fileListAria", { defaultValue: "Skill files" })}
            className="max-h-[520px] overflow-y-auto border-b border-border-subtle bg-bg-secondary/50 p-2 md:border-r md:border-b-0"
          >
            <ul className="space-y-0.5">
              {files.map((file) => {
                const isSelected = file.relative_path === selectedPath;
                const Icon = isMarkdownPath(file.relative_path) ? FileText : FileCode2;
                return (
                  <li key={file.relative_path}>
                    <button
                      type="button"
                      onClick={() => {
                        setSelectedPath(file.relative_path);
                        setViewMode("preview");
                      }}
                      aria-current={isSelected ? "true" : undefined}
                      data-testid={`skill-file-item-${file.relative_path}`}
                      className={cn(
                        "flex w-full items-center justify-between gap-2 rounded-md px-2 py-1.5 text-left text-[12px] transition-colors",
                        isSelected
                          ? "bg-accent/12 font-medium text-primary"
                          : "text-secondary hover:bg-surface-hover",
                      )}
                    >
                      <span className="flex min-w-0 items-center gap-1.5">
                        <Icon className="h-3.5 w-3.5 shrink-0 text-muted" aria-hidden="true" />
                        <span className="truncate font-mono" title={file.relative_path}>
                          {file.relative_path}
                        </span>
                      </span>
                      <span className="shrink-0 text-[11px] tabular-nums text-muted">
                        {formatByteSize(file.size)}
                      </span>
                    </button>
                  </li>
                );
              })}
            </ul>
          </nav>

          {/* Content pane */}
          <div className="min-w-0 max-h-[520px] overflow-auto p-4">
            {fileLoading ? (
              <div className="flex items-center justify-center gap-2 py-12 text-[13px] text-muted">
                <Loader2 className="h-4 w-4 animate-spin" aria-hidden="true" />
                {t("common.loading", { defaultValue: "Loading…" })}
              </div>
            ) : fileError ? (
              <div
                role="alert"
                className="rounded-lg border border-red-500/20 bg-red-500/10 p-3 text-[12px] text-red-600 dark:text-red-400"
              >
                {fileError}
              </div>
            ) : !activeContent ? null : activeContent.content_kind === "text" ? (
              selectedIsMarkdown && viewMode === "preview" ? (
                <SkillMarkdown
                  content={activeContent.text ?? ""}
                  onRelativeLinkClick={handleRelativeLinkClick}
                />
              ) : (
                <pre
                  data-testid="skill-file-raw-content"
                  className="overflow-x-auto whitespace-pre rounded-lg border border-border-subtle bg-background p-3 font-mono text-[12px] leading-5 text-secondary"
                >
                  {activeContent.text ?? ""}
                </pre>
              )
            ) : (
              <div
                data-testid={`skill-file-non-text-${activeContent.content_kind}`}
                className="flex flex-col items-center gap-3 py-10 text-center"
              >
                <HardDrive className="h-6 w-6 text-muted" aria-hidden="true" />
                <div className="space-y-1">
                  <p className="text-[13px] font-medium text-primary">
                    {activeContent.content_kind === "too_large"
                      ? t("skillFiles.tooLargeTitle", {
                          defaultValue: "File is too large to preview inline",
                        })
                      : t("skillFiles.binaryTitle", {
                          defaultValue: "Binary file cannot be previewed inline",
                        })}
                  </p>
                  <p className="text-[12px] text-muted">
                    {t("skillFiles.sizeLabel", {
                      defaultValue: "Size: {{size}}",
                      size: formatByteSize(activeContent.byte_len),
                    })}
                  </p>
                </div>
                <button
                  type="button"
                  onClick={() => void handleRevealFolder()}
                  disabled={revealing}
                  className="inline-flex items-center gap-1.5 rounded-lg border border-border-subtle px-3 py-1.5 text-[12px] font-medium text-secondary transition-colors hover:bg-surface-hover disabled:opacity-50"
                >
                  <FolderOpen className="h-3.5 w-3.5" aria-hidden="true" />
                  {t("skillFiles.revealFolder", { defaultValue: "Reveal Folder" })}
                </button>
              </div>
            )}
          </div>
        </div>
      )}
    </div>
  );
}
