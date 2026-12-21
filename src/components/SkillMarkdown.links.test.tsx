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

describe("SkillMarkdown relative link interception", () => {
  it("prevents default navigation when onRelativeLinkClick returns true", async () => {
    const handler = vi.fn((href: string) => href.startsWith("./"));
    await act(async () =>
      root.render(
        <SkillMarkdown
          content="See [Guide](./references/guide.md) and [Site](https://example.com)."
          onRelativeLinkClick={handler}
        />,
      ),
    );

    const links = Array.from(container.querySelectorAll("a"));
    expect(links).toHaveLength(2);

    const relEvent = new MouseEvent("click", { bubbles: true, cancelable: true });
    await act(async () => {
      links[0].dispatchEvent(relEvent);
    });
    expect(handler).toHaveBeenCalledWith("./references/guide.md");
    expect(relEvent.defaultPrevented).toBe(true);

    const extEvent = new MouseEvent("click", { bubbles: true, cancelable: true });
    await act(async () => {
      links[1].dispatchEvent(extEvent);
    });
    expect(handler).toHaveBeenCalledWith("https://example.com");
    expect(extEvent.defaultPrevented).toBe(false);
  });

  it("strips dangerous schemes and does not invoke onRelativeLinkClick for them", async () => {
    const handler = vi.fn(() => true);
    await act(async () =>
      root.render(
        <SkillMarkdown
          content="[Bad](javascript:alert(1)) [File](file:///etc/passwd)"
          onRelativeLinkClick={handler}
        />,
      ),
    );

    const links = Array.from(container.querySelectorAll("a"));
    for (const link of links) {
      expect(link.getAttribute("href")).toBeNull();
      await act(async () => {
        link.click();
      });
    }
    expect(handler).not.toHaveBeenCalled();
  });
});
