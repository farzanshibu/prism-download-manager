// The networks downloads go through (Settings › Connection › Networks). What this fork adds to
// Prism is in files of its own wherever possible, so that Prism's releases merge without conflicts.

import type { IconName } from "../design/icons/names";

export type NetworkKind = "wifi" | "ethernet" | "mobile" | "vpn" | "virtual" | "other";

export interface ChosenNetwork {
  id: string;
  name: string;
  kind: NetworkKind;
}

/** The setting: downloads go through the chosen networks, all at once (#204). */
export interface Networks {
  enabled?: boolean;
  chosen?: ChosenNetwork[];
}

/** One of the computer's networks. */
export interface NetworkInfo extends ChosenNetwork {
  /** The system's name for the adapter ("en0"). */
  device: string;
  address?: string | null;
  /** A network before this one in the list that is most likely on the same router. */
  sameAs?: string | null;
}

/** What a chosen network does for a running download. */
export interface NetworkProgress extends ChosenNetwork {
  state: "ready" | "not_responding" | "not_connected";
  downloaded: number;
  speed: number;
  connections: number;
}

export function networkIcon(kind: NetworkKind): IconName {
  return kind === "wifi" ? "wifi" : kind === "mobile" ? "phone" : kind === "vpn" ? "shield" : "globe";
}
