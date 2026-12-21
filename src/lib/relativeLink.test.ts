import { describe, expect, it } from "vitest";
import { relativeLinkPath, resolveRelativeSkillPath } from "./relativeLink";

describe("resolveRelativeSkillPath", () => {
  it("resolves sibling, nested, dot, and parent-relative paths against the active document", () => {
    expect(resolveRelativeSkillPath("SKILL.md", "./references/guide.md")).toEqual({
      path: "references/guide.md",
      anchor: null,
    });
    expect(resolveRelativeSkillPath("references/guide.md", "../SKILL.md#usage")).toEqual({
      path: "SKILL.md",
      anchor: "usage",
    });
    expect(resolveRelativeSkillPath("references/sub/a.md", "./b.md?raw=1#sec-2")).toEqual({
      path: "references/sub/b.md",
      anchor: "sec-2",
    });
    expect(resolveRelativeSkillPath("SKILL.md", "docs/My%20File.md")).toEqual({
      path: "docs/My File.md",
      anchor: null,
    });
    expect(relativeLinkPath("./notes/readme.md#top")).toBe("notes/readme.md");
  });

  it("ignores anchor-only, query-only, external, protocol-relative, and root-absolute links", () => {
    for (const href of [
      "",
      "   ",
      "#heading",
      "?tab=diff",
      "https://example.com/docs.md",
      "http://example.com/docs.md",
      "mailto:user@example.com",
      "//cdn.example.com/a.md",
      "/etc/passwd",
      "\\windows\\system32",
    ]) {
      expect(resolveRelativeSkillPath("SKILL.md", href)).toBeNull();
    }
  });

  it("blocks dangerous schemes, root escape traversal, encoded traversal, and NUL bytes", () => {
    for (const href of [
      "javascript:alert(1)",
      "JAVASCRIPT:void(0)",
      "data:text/html,<script>alert(1)</script>",
      "vbscript:msgbox(1)",
      "file:///etc/passwd",
      "../outside.md",
      "references/../../outside.md",
      "%2e%2e/outside.md",
      "docs/foo%00.md",
      "docs/foo\0.md",
      "docs\\..\\secret.md",
    ]) {
      expect(resolveRelativeSkillPath("SKILL.md", href)).toBeNull();
    }
    expect(resolveRelativeSkillPath("references/guide.md", "../../outside.md")).toBeNull();
  });
});
