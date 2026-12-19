import { pubsub } from "./pubsub";

export class FarmingSeeds {
  static async loadFarmingSeeds() {
    const response = await fetch("/data/farming_seeds.json");
    const data = await response.json();
    FarmingSeeds.itemIds = new Set(data.itemIds);

    pubsub.publish("farming-seeds-data-loaded");
  }

  static isFarmingSeed(itemId) {
    return FarmingSeeds.itemIds?.has(itemId) ?? false;
  }
}
