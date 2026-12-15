// sm-2eo.7: the all-clear says only what the owner has to do. A pinned skill
// whose source is gone is no task for the owner, but it is cut off from its
// source, so the all-clear never claims that no skill is.
import { expect, it } from "vitest";
import en from "./en.json";
import zh from "./zh.json";

it("speaks of what waits for the owner, not of skills cut off from their source", () => {
  for (const hint of [en.health.allClearHint, en.health.allClearHintNoBackup]) {
    expect(hint).not.toMatch(/cut off|failing/);
  }
  for (const hint of [zh.health.allClearHint, zh.health.allClearHintNoBackup]) {
    expect(hint).not.toMatch(/断开|失败/);
  }
});
