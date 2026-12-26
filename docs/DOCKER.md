# Prism on a server (Docker)

The image runs Prism's download manager without a desktop and shows Prism's own interface in the
browser. It exists for `amd64` and `arm64` and is built with every release of this fork.

## Start it

```bash
mkdir prism && cd prism
curl -O https://raw.githubusercontent.com/farzanshibu/prism-download-manager/main/server/compose.yml
echo "PRISM_PASSWORD=$(openssl rand -hex 16)" > .env
docker compose up -d
```

Open `http://<server>:8080` and sign in with the password from `.env`. Downloads are in
`./downloads`, Prism's list and settings in `./data`.

Without Compose:

```bash
docker run -d --name prism --restart unless-stopped -p 8080:8080 \
  -v ./data:/data -v ./downloads:/downloads ghcr.io/farzanshibu/prism-server
docker logs prism   # shows the password made up at the first start
```

**Update:** `docker compose pull && docker compose up -d`. Running downloads are saved and go on.
`latest` is the newest version; `1.4` and `1.4.4` stay on theirs.

## On umbrelOS

In *App Store* › *⋯* › *Community App Stores* add
`https://github.com/farzanshibu/umbrel-app-store`, then install *Prism* from it. Umbrel shows the
password when you open the app. Files arrive in *Downloads › prism*.

## Settings

| Variable | |
|---|---|
| `PRISM_PASSWORD` | The password. Or `PRISM_PASSWORD_FILE`: a file with it (a Docker secret). |
| `PUID`, `PGID` | The user of the host whom the files belong to (`1000`, `1000`). |
| `TZ` | Time zone for the scheduler, such as `Europe/Berlin`. |
| `PRISM_DOWNLOAD_DIR` | The downloads folder of the first start (`/downloads`). |
| `PRISM_LISTEN` | Address and port in the container (`0.0.0.0:8080`). |

Everything else is in Prism's own settings. ffmpeg, yt-dlp and Deno are fetched into `/data` when a
video needs them first.

## On the internet

Who has the password can write files on the server, and over plain HTTP the password can be read
on the way. Outside your own network, put a proxy with HTTPS in front and publish the port to it
only (`"127.0.0.1:8080:8080"` in `compose.yml`). With [Caddy](https://caddyserver.com):

```
prism.example.com {
	reverse_proxy 127.0.0.1:8080
}
```

With nginx, also set `proxy_buffering off;`, `client_max_body_size 0;` and
`proxy_set_header X-Forwarded-Proto $scheme;`.

`/logout` signs a browser out.

## Several networks at once

A container sees only Docker's network. To spread downloads over the server's own networks, give
it those: in `compose.yml` replace `ports:` with `network_mode: host`. Then choose the networks in
*Settings › Connection › Networks*. This needs Linux; Docker Desktop has a virtual machine in
between.

## From scripts

Turn it on in *Settings › MCP & CLI*, then:

```bash
docker exec prism prism add https://example.com/file.zip
docker exec prism prism list
docker exec -i prism prism mcp   # MCP server for AI agents
```

The interface's own commands (`server/src/commands.rs`) answer over HTTP too, with the password as
the token:

```bash
curl -H "Authorization: Bearer $PRISM_PASSWORD" -H "Content-Type: application/json" \
  -d '{}' http://localhost:8080/api/invoke/bootstrap   # settings, queues and downloads
```

## What is different from the app

* *Open* downloads the finished file from the server to your computer.
* No browser extension, Prism Send, mini window or drop zone: they need an app on your computer.
* The few dialogs of the server itself (sign-in, choosing a folder) are in English only.
