# Preset tokens: what is left

Both builds now check what they know about a preset against its modification
token, write tokens by the same [rules](ref-compatibility.md#modification-tokens),
and the board keeps [one file per preset](ref-esp32-boot.md#preset-files). Two
things are open.

## Check with the real Device Console

The rules come from recorded Device Console sessions and were tested with scripts
that send the same commands. With the app itself, over the board's bridge:

- [ ] Its own edits, then reconnect: no dialog.
- [ ] A film loaded from ezBEQ into a preset the app edited, then reconnect: which
  dialog appears, and are the filters it shows right?
- [ ] A restart of the board between two sessions: no dialog.
- [ ] "Initialize to default Settings", then `GET /devices/0/snapshot`: complete.
- [ ] An edit in the app, then a backup: the edit is in it.

Newer versions than 1.2.4 open a 2x4 HD only with XMOS firmware 1.86.

## Optional: keep Device Console's files in step

After the board changes a preset that Device Console has a file for, the app only
offers "Initialize to default Settings" or "Disconnect". Its files are on the
computer, so the board can't update them. A helper on that computer, or the desktop
server used as the bridge, could.

- It would find the folder by serial number, product and DSP version (the logic is
  in `daemon/src/state.rs`), take the contents from `GET /devices/0/snapshot`,
  change only the values it knows in `setting*.xml`, and replace the file in one
  step.
- Contents and `<timestamp>` must change together. A matching timestamp on old
  contents hides the difference, which is worse than today's dialog.
- Open: which folder wins when several match, and whether to patch single values or
  write the whole file.

There is no other way to give the app the contents: its manual says that a preset
can't be loaded from the 2x4 HD back into it
(<https://docs.minidsp.com/product-manuals/2x4-hd/device-console.html>).
