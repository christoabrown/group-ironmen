#!/usr/bin/env node
/**
 * Regenerates public/data/farming_seeds.json from the OSRS wiki Seeds page.
 *
 * The wiki page lists every plantable Farming item (seeds, saplings, spores,
 * coral frags, gout tuber) in tables grouped by section. For each section we
 * take the first item link in every data row - the Level column has no link,
 * so the first linked cell is always the plantable (seed or sapling, which
 * lives in a rowspan continuation row).
 *
 * Item names are then resolved against public/data/item_data.json. A name
 * that matches more than one item id (e.g. the quest duplicate "Potato seed"
 * entries) contributes every matching id.
 *
 * Usage: node scripts/update-farming-seeds.js [--check]
 *   --check  exit 1 if the wiki data differs from the committed JSON
 */
const fs = require("fs");
const path = require("path");
const { JSDOM } = require("jsdom");

const WIKI_URL = "https://oldschool.runescape.wiki/w/Seeds";
const USER_AGENT = "Mozilla/5.0 (compatible; GroupIronmenFarmingSeedsUpdater/1.0)";
const DATA_FILE = path.join(__dirname, "..", "public", "data", "farming_seeds.json");
const ITEM_DATA_FILE = path.join(__dirname, "..", "public", "data", "item_data.json");

const SECTIONS = [
  "Allotment seeds",
  "Flower seeds",
  "Herb seeds",
  "Hops seeds",
  "Bush seeds",
  "Tree seeds",
  "Fruit tree seeds",
  "Special seeds",
  "Coral frags",
  "Anima seeds",
  "Hardwood tree seeds",
  "Special tree seeds",
  "Cacti seeds",
];

const DOCUMENT_POSITION_FOLLOWING = 4;

async function fetchWikiHtml() {
  const response = await fetch(WIKI_URL, { headers: { "User-Agent": USER_AGENT } });
  if (!response.ok) {
    throw new Error(`Failed to fetch ${WIKI_URL}: HTTP ${response.status}`);
  }

  return response.text();
}

function extractItemNames(html) {
  const { document } = new JSDOM(html).window;
  const headings = [...document.querySelectorAll("h2, h3")].map((heading) => ({
    el: heading,
    level: heading.tagName === "H2" ? 2 : 3,
    text: heading.textContent.trim(),
  }));
  const allTables = [...document.querySelectorAll("table")];

  const names = [];
  for (const sectionName of SECTIONS) {
    const headingIndex = headings.findIndex((heading) => heading.text === sectionName);
    if (headingIndex === -1) {
      throw new Error(`Wiki section not found: ${sectionName}`);
    }

    const heading = headings[headingIndex];
    let endHeading = null;
    for (let i = headingIndex + 1; i < headings.length; i++) {
      if (headings[i].level <= heading.level) {
        endHeading = headings[i].el;
        break;
      }
    }

    const tables = allTables.filter((table) => {
      const afterHeading = (heading.el.compareDocumentPosition(table) & DOCUMENT_POSITION_FOLLOWING) !== 0;
      const beforeEnd = endHeading
        ? (table.compareDocumentPosition(endHeading) & DOCUMENT_POSITION_FOLLOWING) !== 0
        : true;
      return afterHeading && beforeEnd;
    });

    for (const table of tables) {
      for (const row of table.querySelectorAll("tr")) {
        if (row.querySelectorAll("td").length === 0) continue;
        const link = row.querySelector("a[title]");
        if (!link) continue;
        names.push(link.getAttribute("title").trim());
      }
    }
  }

  return [...new Set(names)].sort();
}

function resolveItemIds(names) {
  const itemData = JSON.parse(fs.readFileSync(ITEM_DATA_FILE, "utf8"));
  const idsByLowerName = new Map();
  for (const [id, details] of Object.entries(itemData)) {
    const key = details.name.toLowerCase();
    if (!idsByLowerName.has(key)) idsByLowerName.set(key, []);
    idsByLowerName.get(key).push(parseInt(id));
  }

  const ids = new Set();
  const missing = [];
  for (const name of names) {
    const matches = idsByLowerName.get(name.toLowerCase());
    if (!matches) {
      missing.push(name);
      continue;
    }

    for (const id of matches) ids.add(id);
  }

  return { ids: [...ids].sort((a, b) => a - b), missing };
}

function main() {
  const checkMode = process.argv.includes("--check");

  return fetchWikiHtml()
    .then(extractItemNames)
    .then((names) => {
      const { ids, missing } = resolveItemIds(names);
      if (missing.length > 0) {
        throw new Error(`Unresolved wiki item names: ${missing.join(", ")}`);
      }

      const data = {
        source: WIKI_URL,
        updated: new Date().toISOString().slice(0, 10),
        itemIds: ids,
      };

      const current = fs.existsSync(DATA_FILE) ? JSON.parse(fs.readFileSync(DATA_FILE, "utf8")) : null;
      const unchanged = current && JSON.stringify(current.itemIds) === JSON.stringify(data.itemIds);

      if (checkMode) {
        if (unchanged) {
          console.log("farming_seeds.json is up to date");
          return;
        }

        console.error("farming_seeds.json is out of date with the wiki Seeds page");
        process.exitCode = 1;
        return;
      }

      if (unchanged) {
        console.log("farming_seeds.json is already up to date");
        return;
      }

      fs.writeFileSync(DATA_FILE, JSON.stringify(data, null, 2) + "\n");
      console.log(`Wrote ${ids.length} farming seed item ids to ${path.relative(process.cwd(), DATA_FILE)}`);
    })
    .catch((error) => {
      console.error(error.message);
      process.exitCode = 1;
    });
}

main();
