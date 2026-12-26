// Several networks at once: the choice in Settings › Connection, and what each does for a download.

import { useEffect, useState } from "react";
import { Icon, type IconName } from "../design/icons";
import { patchSettings } from "../lib/actions";
import { api } from "../lib/api";
import { formatSpeed } from "../lib/format";
import { t } from "../lib/i18n";
import { type ChosenNetwork, networkIcon, type NetworkInfo, type NetworkProgress, type Networks } from "../lib/networks";
import type { Settings } from "../lib/types";
import "../styles/networks.css";
import { Row, Switch } from "./Controls";

const save = (networks: Networks) => void patchSettings({ connection: { networks } });

/** What each of the chosen networks does for a download (nothing while the system decides). */
export function NetworkChips({ networks }: { networks?: NetworkProgress[] }) {
  if (!networks?.length) return null;
  return (
    <ul className="nets" aria-label={t("Networks")}>
      {networks.map((n) => (
        <li key={n.id} className="net" data-state={n.state}>
          <Icon name={networkIcon(n.kind)} size={14} />
          <span className="net__name">{n.name}</span>
          {n.state === "ready" ? (
            <>
              <span className="net__speed">{formatSpeed(n.speed)}</span>
              <span className="net__count">{t("{count} connections", { count: n.connections })}</span>
            </>
          ) : (
            <span className="net__count">{n.state === "not_connected" ? t("Not connected") : t("Not responding")}</span>
          )}
        </li>
      ))}
    </ul>
  );
}

/** The computer's networks, looked at again and again while they are shown: a phone gets plugged in. */
function useNetworks(on: boolean): NetworkInfo[] | null {
  const [list, setList] = useState<NetworkInfo[] | null>(null);
  useEffect(() => {
    if (!on) return;
    let alive = true;
    const look = () =>
      void api.listNetworks().then(
        (l) => alive && setList(l),
        () => alive && setList((l) => l ?? []),
      );
    look();
    const timer = window.setInterval(look, 3000);
    return () => {
      alive = false;
      window.clearInterval(timer);
    };
  }, [on]);
  return list;
}

/** Which of the computer's networks downloads go through, all at once (#204). */
export function NetworkSettings({ s }: { s: Settings }) {
  const { enabled = false, chosen = [] } = s.connection.networks ?? {};
  const list = useNetworks(enabled);
  const isChosen = (id: string) => chosen.some((c) => c.id === id);
  const choose = ({ id, name, kind }: ChosenNetwork, on: boolean) => {
    const rest = chosen.filter((c) => c.id !== id);
    save({ chosen: on ? [...rest, { id, name, kind }] : rest });
  };
  const describe = (n: NetworkInfo) => {
    const twin = list?.find((o) => o.id === n.sameAs);
    return [
      n.address,
      n.device !== n.name && n.device,
      n.kind === "mobile" && t("Can use up mobile data"),
      twin && t("Probably the same router as {name}: together they are no faster", { name: twin.name }),
    ]
      .filter(Boolean)
      .join(" · ");
  };
  const absent = list ? chosen.filter((c) => !list.some((n) => n.id === c.id)) : [];
  const vpn = !!list?.some((n) => n.kind === "vpn" && !isChosen(n.id)) && !!list?.some((n) => n.kind !== "vpn" && isChosen(n.id));
  const proxy = s.proxy.mode === "http" || s.proxy.mode === "socks5";
  const row = (n: ChosenNetwork, hint: string) => (
    <Row
      key={n.id}
      title={
        <span className="net-name">
          <Icon name={networkIcon(n.kind)} size={15} />
          {n.name}
        </span>
      }
      hint={hint}
    >
      <Switch checked={isChosen(n.id)} label={n.name} onChange={(on) => choose(n, on)} />
    </Row>
  );
  const note = (text: string, icon: IconName = "warning") => (
    <div className={`net-note net-note--${icon}`} role="note">
      <Icon name={icon} size={14} />
      <span>{text}</span>
    </div>
  );
  return (
    <div className="group">
      <div className="group__t">{t("Networks")}</div>
      <div className="card">
        <Row
          title={t("Choose the networks for downloads")}
          hint={t("Connections are spread over the chosen networks, so their speeds add up. Videos from sites, streams, torrents and FTP don't use this")}
        >
          <Switch checked={enabled} label={t("Choose the networks for downloads")} onChange={(on) => save({ enabled: on })} />
        </Row>
        {enabled && (
          <>
            {!list && <Row title={t("Loading…")} />}
            {list?.map((n) => row(n, describe(n)))}
            {absent.map((n) => row(n, t("Not connected")))}
            {list && chosen.length === 0 && note(t("Nothing chosen yet: the system decides, as for other apps"), "info")}
            {vpn && note(t("Downloads through the chosen networks go around your VPN"))}
            {proxy && note(t("Sites that use the proxy don't use the chosen networks"))}
          </>
        )}
      </div>
    </div>
  );
}
