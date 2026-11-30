import type { Metadata } from "next";
import { RelayGame } from "@/components/game/relay-game";

const title = "RelayOrb — Engineering puzzle game";
const description = "Build a relay network for a colony of robots. Route requests, resolve object addresses, and bring every reply home in a free browser puzzle game.";

export const metadata: Metadata = {
  title: { absolute: title },
  description,
  alternates: { canonical: "/" },
  openGraph: { title, description, url: "/", siteName: "RelayOrb", type: "website" },
  twitter: { card: "summary", title, description },
};

export default function HomePage() {
  return <RelayGame />;
}
