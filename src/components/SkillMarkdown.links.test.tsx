// @vitest-environment jsdom
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { SkillMarkdown } from "./SkillMarkdown";

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

describe("SkillMarkdown relative link interception & href allowlist (CODEX-W10-W3-3)", () => {
  it("routes valid enumerated relative links via normalized path without href and keeps safe external links navigable", async () => {
    const handler = vi.fn(() => true);
    await act(async () =>
      root.render(
        <SkillMarkdown
          content="See [Guide](./references/guide.md), [Site](https://example.com), and [Mail](mailto:dev@example.com)."
          canResolveRelativeLink={(path) => path === "references/guide.md"}
          onRelativeLinkClick={handler}
        />,
      ),
    );

    const links = Array.from(container.querySelectorAll("a"));
    expect(links).toHaveLength(3);

    // Valid relative link has no raw href and dispatches normalized path.
    expect(links[0].getAttribute("href")).toBeNull();
    const relEvent = new MouseEvent("click", { bubbles: true, cancelable: true });
    await act(async () => {
      links[0].dispatchEvent(relEvent);
    });
    expect(handler).toHaveBeenCalledTimes(1);
    expect(handler).toHaveBeenCalledWith("references/guide.md");
    expect(relEvent.defaultPrevented).toBe(true);

    // Safe external links retain href and do not invoke relative handler.
    expect(links[1].getAttribute("href")).toBe("https://example.com");
    expect(links[1].getAttribute("target")).toBe("_blank");
    const extEvent = new MouseEvent("click", { bubbles: true, cancelable: true });
    await act(async () => {
      links[1].dispatchEvent(extEvent);
    });
    expect(extEvent.defaultPrevented).toBe(false);

    expect(links[2].getAttribute("href")).toBe("mailto:dev@example.com");
    expect(handler).toHaveBeenCalledTimes(1);
  });

  it("strips href and suppresses clicks on protocol-relative, escaping, dangerous-scheme, and unenumerated relative links", async () => {
    const handler = vi.fn(() => true);
    await act(async () =>
      root.render(
        <SkillMarkdown
          content={[
            "[Proto](//evil.example/payload)",
            "[Escape](../../etc/passwd)",
            "[JS](javascript:alert(1))",
            "[Data](data:text/html,<script>alert(1)</script>)",
            "[File](file:///etc/passwd)",
            "[Missing](./missing-doc.md)",
          ].join(" ")}
          canResolveRelativeLink={(path) => path === "references/guide.md"}
          onRelativeLinkClick={handler}
        />,
      ),
    );

    const links = Array.from(container.querySelectorAll("a"));
    expect(links).toHaveLength(6);
    for (const link of links) {
      expect(link.getAttribute("href")).toBeNull();
      const clickEv = new MouseEvent("click", { bubbles: true, cancelable: true });
      await act(async () => {
        link.dispatchEvent(clickEv);
      });
      expect(clickEv.defaultPrevented).toBe(true);
    }
    expect(handler).not.toHaveBeenCalled();
  });
});
