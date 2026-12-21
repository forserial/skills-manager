import { describe, expect, it } from "vitest";
import {
  countSkillsByTag,
  formatFacetedTag,
  groupTagsByFacet,
  isValidCustomFacetPrefix,
  isValidTagString,
  parseTagFacet,
  TAG_FACET_GROUP_ORDER,
} from "./tagFacets";

describe("tagFacets helpers", () => {
  it("parses known facets, custom facets, unprefixed tags, and multi-colon values", () => {
    expect(parseTagFacet("domain:acumatica")).toEqual({
      raw: "domain:acumatica",
      facet: "domain",
      customFacet: null,
      value: "acumatica",
      isPrefixed: true,
    });
    expect(parseTagFacet("WORKFLOW:needs-review")).toEqual({
      raw: "WORKFLOW:needs-review",
      facet: "workflow",
      customFacet: null,
      value: "needs-review",
      isPrefixed: true,
    });
    expect(parseTagFacet("origin:internal")).toEqual({
      raw: "origin:internal",
      facet: "origin",
      customFacet: null,
      value: "internal",
      isPrefixed: true,
    });
    expect(parseTagFacet("domain:sub:topic")).toEqual({
      raw: "domain:sub:topic",
      facet: "domain",
      customFacet: null,
      value: "sub:topic",
      isPrefixed: true,
    });
    expect(parseTagFacet("team_1:core-ops")).toEqual({
      raw: "team_1:core-ops",
      facet: "custom",
      customFacet: "team_1",
      value: "core-ops",
      isPrefixed: true,
    });
    expect(parseTagFacet("rust")).toEqual({
      raw: "rust",
      facet: null,
      customFacet: null,
      value: "rust",
      isPrefixed: false,
    });
    expect(parseTagFacet("   ")).toEqual({
      raw: "",
      facet: null,
      customFacet: null,
      value: "",
      isPrefixed: false,
    });
    // Invalid custom prefix (uppercase non-known facet) falls back to unfaceted.
    expect(parseTagFacet("BadPrefix:value")).toEqual({
      raw: "BadPrefix:value",
      facet: null,
      customFacet: null,
      value: "BadPrefix:value",
      isPrefixed: false,
    });
  });

  it("groups tags in deterministic facet order, deduplicates, and omits empty groups", () => {
    const groups = groupTagsByFacet([
      "zeta",
      "origin:fork",
      "domain:rust",
      "workflow:wip",
      "domain:acumatica",
      "domain:rust",
      "team:platform",
      "alpha",
      "client:acme",
      "   ",
    ]);

    expect(groups.map((g) => g.key)).toEqual(TAG_FACET_GROUP_ORDER);
    expect(groups[0].tags.map((t) => t.raw)).toEqual([
      "domain:acumatica",
      "domain:rust",
    ]);
    expect(groups[1].tags.map((t) => t.raw)).toEqual(["workflow:wip"]);
    expect(groups[2].tags.map((t) => t.raw)).toEqual(["origin:fork"]);
    expect(groups[3].tags.map((t) => t.raw)).toEqual([
      "client:acme",
      "team:platform",
    ]);
    expect(groups[4].tags.map((t) => t.raw)).toEqual(["alpha", "zeta"]);

    // Only non-empty groups are returned.
    expect(groupTagsByFacet(["workflow:hold"]).map((g) => g.key)).toEqual([
      "workflow",
    ]);
  });

  it("validates and formats faceted tags matching Rust tag_facets rules", () => {
    expect(isValidCustomFacetPrefix("team-1_a")).toBe(true);
    expect(isValidCustomFacetPrefix("Team")).toBe(false);
    expect(isValidCustomFacetPrefix("-bad")).toBe(false);
    expect(isValidCustomFacetPrefix("")).toBe(false);

    expect(isValidTagString("domain:rust")).toBe(true);
    expect(isValidTagString("team:ops")).toBe(true);
    expect(isValidTagString("plain-tag")).toBe(true);
    expect(isValidTagString("")).toBe(false);
    expect(isValidTagString(":missing-prefix")).toBe(false);
    expect(isValidTagString("domain:")).toBe(false);
    expect(isValidTagString("BadCustom:val")).toBe(false);
    expect(isValidTagString("domain:bad\nval")).toBe(false);

    expect(formatFacetedTag("domain", " acumatica ")).toBe("domain:acumatica");
    expect(formatFacetedTag("workflow", "needs-review")).toBe(
      "workflow:needs-review",
    );
    expect(formatFacetedTag("origin", "local")).toBe("origin:local");
    expect(formatFacetedTag("custom", "erp", "client")).toBe("client:erp");
    expect(formatFacetedTag(null, "legacy-tag")).toBe("legacy-tag");

    expect(() => formatFacetedTag("domain", "   ")).toThrow();
    expect(() => formatFacetedTag("custom", "erp", "BAD")).toThrow();
    expect(() => formatFacetedTag(null, "domain:")).toThrow();
  });

  it("counts distinct skills carrying each tag", () => {
    const counts = countSkillsByTag([
      { tags: ["domain:rust", "domain:rust", "workflow:wip"] },
      { tags: ["domain:rust", "origin:fork"] },
      { tags: ["   ", "origin:fork"] },
    ]);

    expect(counts.get("domain:rust")).toBe(2);
    expect(counts.get("workflow:wip")).toBe(1);
    expect(counts.get("origin:fork")).toBe(2);
    expect(counts.size).toBe(3);
  });
});
