import { readFileSync } from "node:fs";
import { join } from "node:path";
import { pricesOn } from "@/lib/pricesOn";

export type Rates = {
  input_micros_per_million?: number;
  output_micros_per_million?: number;
  cache_read_micros_per_million?: number;
  cache_write_micros_per_million?: number;
  cache_write_1h_micros_per_million?: number;
};
export type Media = {
  micros_per_image?: number | Record<string, number>;
  image_input_micros_per_million?: number;
  image_output_micros_per_million?: number;
  audio_input_micros_per_million?: number;
  audio_output_micros_per_million?: number;
  characters_micros_per_million?: number;
  audio_micros_per_hour?: number;
  rerank_micros_per_search?: number;
  micros_per_video_second?: Record<string, number>;
  micros_per_video_picture?: number;
  micros_per_page?: number;
  micros_per_annotated_page?: number;
};
export type Prices = Rates & {
  web_search_micros_per_call?: number;
  long_context?: Rates & { above_input_tokens: number };
  media?: Media;
  batch?: Prices;
};
export type Model = {
  context_tokens?: number;
  max_output_tokens?: number;
  prices: Prices;
  changes?: { from: string; prices: Prices }[];
  checked?: string;
};
export type PriceSource = { source: string; checked: string; models: Record<string, Model> };

export const priceList: { published: string; providers: Record<string, PriceSource> } = JSON.parse(
  readFileSync(join(process.cwd(), "public/prices/v3.json"), "utf8"),
);

const published = priceList.published.slice(0, 10);
for (const { models } of Object.values(priceList.providers)) {
  for (const model of Object.values(models)) {
    model.prices = pricesOn(model, published);
    model.changes = model.changes?.filter(change => change.from > published);
  }
}

export const modelCount = Object.values(priceList.providers).reduce(
  (total, provider) => total + Object.keys(provider.models).length,
  0,
);

export const day = (date: string) =>
  new Date(date).toLocaleDateString("en-US", { year: "numeric", month: "long", day: "numeric", timeZone: "UTC" });

export function usd(micros?: number) {
  if (micros === undefined) return "";
  return `$${(micros / 1e6).toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 6 })}`;
}

/** What isn't a price per million tokens of text, in words. */
export function otherPrices({ media, web_search_micros_per_call }: Prices): string[] {
  const all: string[] = [];
  const add = (micros: number | undefined, unit: string) => {
    if (micros !== undefined) all.push(`${usd(micros)} ${unit}`);
  };
  add(media?.image_input_micros_per_million, "per million image tokens in");
  add(media?.image_output_micros_per_million, "per million image tokens out");
  if (typeof media?.micros_per_image === "number") {
    add(media.micros_per_image, "an image");
  } else if (media?.micros_per_image) {
    const each = Object.values(media.micros_per_image);
    all.push(`${usd(Math.min(...each))} to ${usd(Math.max(...each))} an image`);
  }
  add(media?.audio_input_micros_per_million, "per million audio tokens in");
  add(media?.audio_output_micros_per_million, "per million audio tokens out");
  add(media?.characters_micros_per_million, "per million characters");
  add(media?.audio_micros_per_hour, "an hour of audio");
  const video = Object.values(media?.micros_per_video_second ?? {});
  if (video.length > 1) {
    all.push(`${usd(Math.min(...video))} to ${usd(Math.max(...video))} a second of video`);
  } else {
    add(video[0], "a second of video");
  }
  add(media?.micros_per_video_picture, "for a picture that a video starts with");
  add(media?.rerank_micros_per_search, "a search");
  add(media?.micros_per_page, "a page");
  add(media?.micros_per_annotated_page, "a page with annotations");
  add(web_search_micros_per_call, "a web search");
  return all;
}
