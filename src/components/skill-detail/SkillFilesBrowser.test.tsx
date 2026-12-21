// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { SkillFilesBrowser } from "./SkillFilesBrowser";
import type { SkillFileContentDto, SkillFileDto } from "../../lib/curationApi";

const { invokeMock } = vi.hoisted(() => ({
  invokeMock: vi.fn(),
}));

vi.mock("@tauri-apps/api/core", () => ({
  invoke: invokeMock,
}));

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (_key: string, opts?: Record<string, unknown>) =>
      typeof opts?.defaultValue === "string"
        ? opts.defaultValue.replace(/\{\{(\w+)\}\}/g, (_, k: string) => String(opts[k] ?? ""))
        : _key,
  }),
}));

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  invokeMock.mockReset();
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

async function flush() {
  await act(async () => {
    await Promise.resolve();
    await Promise.resolve();
  });
}

describe("SkillFilesBrowser", () => {
  it("auto-selects SKILL.md, follows relative links in-place, toggles Raw/Preview, and handles binary/too_large states", async () => {
    const files: SkillFileDto[] = [
      { relative_path: "assets/logo.png", size: 4096, executable: false },
      { relative_path: "references/guide.md", size: 120, executable: false },
      { relative_path: "scripts/run.sh", size: 64, executable: true },
      { relative_path: "SKILL.md", size: 80, executable: false },
    ];
    const contents: Record<string, SkillFileContentDto> = {
      "SKILL.md": {
        relative_path: "SKILL.md",
        content_kind: "text",
        text: "# Hello\n\nRead [the guide](./references/guide.md) first.",
        byte_len: 80,
      },
      "references/guide.md": {
        relative_path: "references/guide.md",
        content_kind: "text",
        text: "# Guide\n\nDetailed steps.",
        byte_len: 120,
      },
      "assets/logo.png": {
        relative_path: "assets/logo.png",
        content_kind: "binary",
        text: null,
        byte_len: 4096,
      },
      "scripts/run.sh": {
        relative_path: "scripts/run.sh",
        content_kind: "too_large",
        text: null,
        byte_len: 2 * 1024 * 1024,
      },
    };

    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_skill_files") return files;
      if (cmd === "read_skill_file") {
        return contents[String(args?.relativePath ?? "")];
      }
      if (cmd === "reveal_skill_folder") return null;
      return null;
    });

    await act(async () => root.render(<SkillFilesBrowser skillId="s-files" />));
    await flush();

    // Auto-selects SKILL.md over alphabetically earlier files.
    expect(
      container.querySelector('[data-testid="skill-files-active-path"]')?.textContent,
    ).toBe("SKILL.md");
    expect(container.textContent).toContain("Hello");

    // Toggle Raw mode for Markdown.
    const rawBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent?.includes("Raw"),
    )!;
    await act(async () => rawBtn.click());
    expect(
      container.querySelector('[data-testid="skill-file-raw-content"]')?.textContent,
    ).toContain("# Hello");

    // Switch back to Preview and click the relative Markdown link.
    const previewBtn = Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent?.includes("Preview"),
    )!;
    await act(async () => previewBtn.click());
    const link = container.querySelector("a")!;
    await act(async () => link.click());
    await flush();

    expect(
      container.querySelector('[data-testid="skill-files-active-path"]')?.textContent,
    ).toBe("references/guide.md");
    expect(container.textContent).toContain("Detailed steps.");

    // Binary file renders safe non-crashing card with byte size.
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="skill-file-item-assets/logo.png"]')!
        .click();
    });
    await flush();
    expect(
      container.querySelector('[data-testid="skill-file-non-text-binary"]')?.textContent,
    ).toContain("4.0 KB");

    // Too-large file renders safe non-crashing card.
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="skill-file-item-scripts/run.sh"]')!
        .click();
    });
    await flush();
    expect(
      container.querySelector('[data-testid="skill-file-non-text-too_large"]')?.textContent,
    ).toContain("2.0 MB");

    // Reveal Folder calls reveal_skill_folder with skillId.
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="skill-files-reveal-btn"]')!
        .click();
    });
    expect(invokeMock).toHaveBeenCalledWith("reveal_skill_folder", {
      skillId: "s-files",
    });
  });

  it("drops stale read_skill_file responses when clicking rapidly across files", async () => {
    const files: SkillFileDto[] = [
      { relative_path: "SKILL.md", size: 20, executable: false },
      { relative_path: "second.txt", size: 20, executable: false },
    ];
    let resolveFirst!: (value: SkillFileContentDto) => void;
    let resolveSecond!: (value: SkillFileContentDto) => void;

    invokeMock.mockImplementation((cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_skill_files") return Promise.resolve(files);
      if (cmd === "read_skill_file" && args?.relativePath === "SKILL.md") {
        return new Promise<SkillFileContentDto>((res) => {
          resolveFirst = res;
        });
      }
      if (cmd === "read_skill_file" && args?.relativePath === "second.txt") {
        return new Promise<SkillFileContentDto>((res) => {
          resolveSecond = res;
        });
      }
      return Promise.resolve(null);
    });

    await act(async () => root.render(<SkillFilesBrowser skillId="s-race" />));
    await flush();

    // Rapidly click second.txt before SKILL.md resolves.
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="skill-file-item-second.txt"]')!
        .click();
    });

    // Resolve second.txt first, then resolve stale SKILL.md out of order.
    await act(async () => {
      resolveSecond({
        relative_path: "second.txt",
        content_kind: "text",
        text: "SECOND CONTENT",
        byte_len: 14,
      });
    });
    await act(async () => {
      resolveFirst({
        relative_path: "SKILL.md",
        content_kind: "text",
        text: "STALE FIRST CONTENT",
        byte_len: 19,
      });
    });

    expect(container.textContent).toContain("SECOND CONTENT");
    expect(container.textContent).not.toContain("STALE FIRST CONTENT");
  });

  it("surfaces reveal_skill_folder IPC errors cleanly without unhandled rejection", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "list_skill_files") return [];
      if (cmd === "reveal_skill_folder") {
        throw { kind: "io", message: "Offline WSL path" };
      }
      return null;
    });

    await act(async () => root.render(<SkillFilesBrowser skillId="s-wsl" />));
    await flush();

    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="skill-files-reveal-btn"]')!
        .click();
    });
    await flush();

    expect(
      container.querySelector('[data-testid="skill-files-reveal-error"]')?.textContent,
    ).toBe("Offline WSL path");
  });

  it("reloads active file content on Refresh, recovers from transient read failures, and keeps manual selection after one-shot requestedFile (AGY-W10-W3-3, CODEX-W10-W3-5)", async () => {
    const files: SkillFileDto[] = [
      { relative_path: "SKILL.md", size: 40, executable: false },
      { relative_path: "references/guide.md", size: 40, executable: false },
    ];
    let skillMdReadCount = 0;

    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_skill_files") return files;
      if (cmd === "read_skill_file" && args?.relativePath === "references/guide.md") {
        return {
          relative_path: "references/guide.md",
          content_kind: "text",
          text: "# Guide V1",
          byte_len: 10,
        };
      }
      if (cmd === "read_skill_file" && args?.relativePath === "SKILL.md") {
        skillMdReadCount += 1;
        if (skillMdReadCount === 1) {
          throw new Error("Transient file lock");
        }
        return {
          relative_path: "SKILL.md",
          content_kind: "text",
          text: skillMdReadCount === 2 ? "# Skill V1" : "# Skill V2 Updated",
          byte_len: 18,
        };
      }
      return null;
    });

    await act(async () =>
      root.render(
        <SkillFilesBrowser
          skillId="s-refresh"
          requestedFile={{ path: "references/guide.md", requestId: 1 }}
        />,
      ),
    );
    await flush();

    // One-shot requestedFile selects references/guide.md initially.
    expect(
      container.querySelector('[data-testid="skill-files-active-path"]')?.textContent,
    ).toBe("references/guide.md");

    // User manually selects SKILL.md -> first read fails transiently.
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="skill-file-item-SKILL.md"]')!
        .click();
    });
    await flush();
    expect(
      container.querySelector('[data-testid="skill-files-active-path"]')?.textContent,
    ).toBe("SKILL.md");
    expect(container.textContent).toContain("Transient file lock");

    // Clicking Refresh stays on SKILL.md (does NOT snap back to requestedFile) and retries read.
    const refreshBtn = container.querySelector<HTMLButtonElement>(
      '[data-testid="skill-files-refresh-btn"]',
    )!;
    await act(async () => refreshBtn.click());
    await flush();
    expect(
      container.querySelector('[data-testid="skill-files-active-path"]')?.textContent,
    ).toBe("SKILL.md");
    expect(container.textContent).toContain("Skill V1");

    // Clicking Refresh again reloads externally edited SKILL.md content.
    await act(async () => refreshBtn.click());
    await flush();
    expect(
      container.querySelector('[data-testid="skill-files-active-path"]')?.textContent,
    ).toBe("SKILL.md");
    expect(container.textContent).toContain("Skill V2 Updated");
    expect(skillMdReadCount).toBe(3);
  });

  it("blocks protocol-relative, traversal, and missing markdown links inside preview while allowing enumerated links (CODEX-W10-W3-3)", async () => {
    const files: SkillFileDto[] = [
      { relative_path: "SKILL.md", size: 120, executable: false },
      { relative_path: "references/guide.md", size: 40, executable: false },
    ];
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_skill_files") return files;
      if (cmd === "read_skill_file" && args?.relativePath === "SKILL.md") {
        return {
          relative_path: "SKILL.md",
          content_kind: "text",
          text: "[Proto](//evil.example/a) [Esc](../../etc/passwd) [Missing](./nope.md) [Valid](./references/guide.md)",
          byte_len: 120,
        };
      }
      if (cmd === "read_skill_file" && args?.relativePath === "references/guide.md") {
        return {
          relative_path: "references/guide.md",
          content_kind: "text",
          text: "# Valid Guide",
          byte_len: 13,
        };
      }
      return null;
    });

    await act(async () => root.render(<SkillFilesBrowser skillId="s-links" />));
    await flush();

    const links = Array.from(container.querySelectorAll("a"));
    expect(links).toHaveLength(4);
    for (const link of links) {
      expect(link.getAttribute("href")).toBeNull();
    }

    const readCallsBefore = invokeMock.mock.calls.filter(([c]) => c === "read_skill_file").length;
    await act(async () => {
      links[0].click();
      links[1].click();
      links[2].click();
    });
    await flush();
    expect(invokeMock.mock.calls.filter(([c]) => c === "read_skill_file").length).toBe(
      readCallsBefore,
    );
    expect(
      container.querySelector('[data-testid="skill-files-active-path"]')?.textContent,
    ).toBe("SKILL.md");

    await act(async () => links[3].click());
    await flush();
    expect(
      container.querySelector('[data-testid="skill-files-active-path"]')?.textContent,
    ).toBe("references/guide.md");
  });

  it("renders an explicit unavailable state when requestedFile is absent instead of falling back to SKILL.md (CODEX-W10-W3-3)", async () => {
    const files: SkillFileDto[] = [
      { relative_path: "SKILL.md", size: 40, executable: false },
      { relative_path: "references/guide.md", size: 40, executable: false },
    ];
    invokeMock.mockImplementation(async (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "list_skill_files") return files;
      if (cmd === "read_skill_file") {
        return {
          relative_path: String(args?.relativePath ?? ""),
          content_kind: "text",
          text: `# Loaded ${String(args?.relativePath ?? "")}`,
          byte_len: 20,
        };
      }
      return null;
    });

    await act(async () =>
      root.render(
        <SkillFilesBrowser
          skillId="s-missing-jump"
          requestedFile={{ path: "docs/missing.md", requestId: 1 }}
        />,
      ),
    );
    await flush();

    // Must render explicit unavailable notice for docs/missing.md and NEVER read SKILL.md.
    const unavailable = container.querySelector('[data-testid="skill-file-unavailable"]');
    expect(unavailable).not.toBeNull();
    expect(unavailable?.textContent).toContain("docs/missing.md");
    expect(container.querySelector('[data-testid="skill-files-active-path"]')).toBeNull();
    expect(invokeMock.mock.calls.filter(([c]) => c === "read_skill_file")).toHaveLength(0);

    // Selecting an existing file from the tree clears unavailable state and loads that file.
    await act(async () => {
      container
        .querySelector<HTMLButtonElement>('[data-testid="skill-file-item-SKILL.md"]')!
        .click();
    });
    await flush();
    expect(container.querySelector('[data-testid="skill-file-unavailable"]')).toBeNull();
    expect(
      container.querySelector('[data-testid="skill-files-active-path"]')?.textContent,
    ).toBe("SKILL.md");
    expect(container.textContent).toContain("Loaded SKILL.md");
  });
});
