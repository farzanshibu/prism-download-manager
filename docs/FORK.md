# How this fork stays up to date

This fork is [Prism](https://github.com/FortoGraphy/prism-download-manager) with
[downloads over several networks at once](../ARCHITECTURE.md#42-key-algorithms). Its versions have
Prism's numbers and appear a few hours after Prism's.

1. **Every 6 hours** [`follow.yml`](../.github/workflows/follow.yml) looks for a new Prism
   release. It merges the release (not the commits after it), runs the tests on Windows, Linux
   and macOS, and only then moves `main` and sets the version's tag.
2. The tag starts [`release.yml`](../.github/workflows/release.yml), Prism's own build. It
   publishes the installers and `latest.json` on this fork's releases page.
3. The tag also starts [`docker.yml`](../.github/workflows/docker.yml): the
   [image for servers](DOCKER.md). If it fails (Prism's core changed, and `server/` has to follow),
   the app's release still comes out. The [store for umbrelOS](https://github.com/farzanshibu/umbrel-app-store)
   looks for a new image every few hours by itself.
4. **The app** reads that `latest.json` and offers the update. It installs only files signed
   with this fork's key.

Run it at once: *Actions* → *Follow Prism's releases* → *Run workflow*.

## When it needs you

GitHub emails you when a run fails, and again every 6 hours until it is settled. Installed apps
stay on the version they have. Prism's next release is tried all the same.

* **"need a merge by hand"**: Prism changed the same lines as this fork. Translations,
  `Cargo.lock`, Markdown and lines that were only added next to a change are settled by
  [`merge-release.py`](../scripts/fork/merge-release.py) (the merge commit names the files); for
  anything else:

  ```bash
  git switch main
  git pull --no-rebase https://github.com/FortoGraphy/prism-download-manager refs/tags/v1.4.5
  # settle the conflicts, commit, then
  git push origin main
  ```

  and run the workflow again: it goes on with the tests.
* **The tests fail**: the run's summary links to them. Fix it on `main` like a conflict, or run the
  workflow by hand to test the same merge again.

What this fork adds is in files of its own wherever possible (`networks` in the name, and
`crates/prism-engine/src/net/`), with one-line hooks in Prism's: that keeps conflicts rare.

Texts of this fork that a new language lacks are shown in English until someone translates them.

A change of this fork alone reaches installed apps with Prism's next release: the updater goes by
the version number.

## Secrets (Settings › Secrets and variables › Actions)

| Name | What for |
|---|---|
| `TAURI_SIGNING_PRIVATE_KEY` | Signs the updates. The app accepts no other key (`pubkey` in `app/src-tauri/tauri.conf.json`). **Keep a copy**: GitHub never shows it again, and without it installed apps can't be updated any more. |
| `SYNC_DEPLOY_KEY` | A deploy key that may write to this repository only. GitHub's own token can't push a merge that changes workflow files. |
