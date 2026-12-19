import { describe, expect, it, beforeEach } from "vitest";
import { FarmingSeeds } from "../src/data/farming-seeds";
import { pubsub } from "../src/data/pubsub";

describe("farming-seeds", () => {
  beforeEach(() => {
    FarmingSeeds.itemIds = new Set([5318, 5309]);
    pubsub.unpublishAll();
  });

  it("recognizes known farming seed ids", () => {
    expect(FarmingSeeds.isFarmingSeed(5318)).toBe(true);
    expect(FarmingSeeds.isFarmingSeed(5309)).toBe(true);
  });

  it("rejects non-seed item ids", () => {
    expect(FarmingSeeds.isFarmingSeed(4151)).toBe(false);
    expect(FarmingSeeds.isFarmingSeed(995)).toBe(false);
  });

  it("returns false before data is loaded", () => {
    FarmingSeeds.itemIds = undefined;
    expect(FarmingSeeds.isFarmingSeed(5318)).toBe(false);
  });
});
