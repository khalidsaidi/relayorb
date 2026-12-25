// Puts the gateway's price list where the site serves it. The deploy job writes a freshly
// dated copy first, and this keeps the newer of the two.
import { copyFileSync, existsSync, mkdirSync, readFileSync } from "node:fs";

const committed = new URL("../../crates/relayorb/src/gateway/prices.json", import.meta.url);
const served = new URL("../public/prices/v1.json", import.meta.url);
const published = file => Date.parse(JSON.parse(readFileSync(file, "utf8")).published);

if (!existsSync(served) || published(served) < published(committed)) {
  mkdirSync(new URL(".", served), { recursive: true });
  copyFileSync(committed, served);
}
