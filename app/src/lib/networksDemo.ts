// The demo's networks (the UI outside Tauri, see mock.ts).

import type { NetworkInfo, NetworkProgress } from "./networks";
import type { DownloadItem, SegmentInfo, Settings } from "./types";

export const NETWORKS: NetworkInfo[] = [
  { id: "eth", name: "Ethernet", kind: "ethernet", device: "Ethernet", address: "192.168.1.20", sameAs: null },
  { id: "wifi", name: "Wi-Fi", kind: "wifi", device: "Wi-Fi", address: "192.168.1.34", sameAs: "eth" },
  { id: "phone", name: "Apple Mobile Device Ethernet", kind: "mobile", device: "Ethernet 3", address: "172.20.10.2", sameAs: null },
];

/** A download's connections, dealt out over the chosen networks. */
export function demoNetworks(item: DownloadItem, segments: SegmentInfo[], settings: Settings): NetworkProgress[] {
  const { enabled, chosen = [] } = settings.connection.networks ?? {};
  if (!enabled || item.status !== "downloading") return [];
  const sum = (list: SegmentInfo[], value: (s: SegmentInfo) => number) => list.reduce((total, s) => total + value(s), 0);
  return chosen.map((n, i) => {
    const own = segments.filter((s, k) => s.state === "active" && k % chosen.length === i);
    return { ...n, state: "ready", downloaded: sum(own, (s) => s.pos - s.start), speed: sum(own, (s) => s.speed), connections: own.length };
  });
}
