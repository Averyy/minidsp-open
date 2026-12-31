# Security

minidsp-open trusts every client on its LAN. Don't make it reachable from the
Internet or from an untrusted network. This file says what others on the LAN can do,
what the board's optional password protects, and how to report a vulnerability.

## Without a password

This is the default on the board and the only mode on desktop.

- Anyone on the LAN can read and change everything over HTTP, WebSocket and the TCP bridge. On the board they can also read the log and install firmware, which isn't signed.
- The desktop server listens on every interface (HTTP on `0.0.0.0:5380`, the bridge on `0.0.0.0:5333`) and on the Unix socket `/tmp/minidsp.sock` with mode `0766`, which every local user can use. `minidsp server --bind` changes the HTTP address, the [config file](docs/ref-compatibility.md#config-file-contract) both.
- The board's setup network is open, and its page uses plain HTTP. The board's WiFi can be changed only there. In setup mode the board takes no firmware uploads.
- Another source for the board's web page and catalogue can be set only in development builds, and not in setup mode.
- The board uses IPv4 only. IPv6 is compiled out, so a router that advertises IPv6 prefixes can't give it an address.

## Pages in a browser

A web page can change something or open a WebSocket only if its origin is [local or configured](docs/ref-compatibility.md#browser-origins). Pages under a public DNS name are refused, even if the request goes to that name, so DNS rebinding can't change anything.

- It can still read: with no password set, such a page can fetch GET routes, for example the status, the configuration, the log and the WiFi name.
- `cors_origin = "*"` in the desktop config file turns the check off.
- Programs that send no `Origin` header aren't checked. The check doesn't replace a login.

## The board's password

Off by default. Set it on `/status` under "Device password", or in the first WiFi setup. To change or clear it you have to be logged in and enter the current one. How each client logs in is in the [compatibility contract](docs/ref-compatibility.md#optional-esp32-password).

While it is set:

- Every page, route and WebSocket needs a login, including settings, logs, playback and firmware uploads. Public are only the login page, CORS preflights and, in setup mode, the start page and the addresses that phones request to find such a page. Saving WiFi there needs the password.
- TCP 5333 and UDP 3999 are off, and open bridge connections are closed. Device Console and MiniDSP's mobile app can't log in, so they don't work. mDNS stays on.

What it doesn't protect against:

- **Plain HTTP doesn't encrypt passwords or tokens.** Anyone who can intercept LAN traffic can capture and reuse them. The cookie's `HttpOnly` and `SameSite=Strict` and the origin check don't prevent that.
- Whoever is logged in, or can connect to the board's USB port, can replace the firmware and read the stored secrets.

| Part | Rule |
|---|---|
| Storage | PBKDF2-HMAC-SHA256, random salt, 10,000 iterations, in a record with a version number |
| Sessions | 8 at most, in RAM. One ends after 30 minutes without use, after 12 hours, at logout and at a restart |
| Password changed or cleared | Ends every session and closes every WebSocket |
| Basic credentials | Cached for five minutes as an HMAC with a key that is new at each start. A WebSocket opened with them stays open until the password changes |
| Wrong passwords | After 3 from one address or 10 in all, the board answers 429 without checking the password. The wait starts at 1 s and doubles up to 64 s. One address can't lock out the others; several guessing at once can delay every login. A change of the password by someone who is logged in ignores the total |

## Lost password

Hold the board's BOOT button for ten seconds after it has started. That clears the password and the WiFi settings and restarts the board in setup mode ([steps, and what to do without the button](docs/ref-esp32-boot.md#password-and-wifi-recovery)). The serial port takes no commands.

A board that can't read its stored password, because of damaged flash or a newer format after a rollback, stays locked. The button clears it too. Writing only a new app image over USB keeps the password.

## Maximum volume

The [limit](docs/ref-compatibility.md#maximum-master-volume) in `/settings`, also on the board's `/status`, caps every master volume that is written over HTTP, WebSocket or the TCP bridge, and by the rattle finder. It is off by default. It is a safety limit, not access control: every client that can log in, or any client without a password, can change it. The MiniDSP's knob and remote and a CLI on direct USB aren't limited.

## Reporting a vulnerability

Use [GitHub private vulnerability reporting](https://github.com/Averyy/minidsp-open/security/advisories/new), not a public issue. Include the affected version, the steps to reproduce it and the impact.
