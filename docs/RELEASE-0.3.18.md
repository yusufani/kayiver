# Kayıver v0.3.18-dev

- The pairing panel can scan the local network again after the other computer
  generates its PIN. It shows manual pairing instructions when no hosts appear.
- The PIN panel shows the host address with its port. Selecting a discovered
  device keeps the advertised port.
- The [first-run guide](FIRST-RUN.md) covers installation, macOS permissions,
  pairing by PIN, and diagnosing a Mac that Windows cannot see. The download
  page now links to the development release directly.

The previous extra-display runs produced macOS test builds. The release workflow
requires a version tag or an explicit publish request to create a draft. The
earlier v0.3.17-dev tag run also stopped at Windows verification when the scan
host reported that the candidate path or extension was excluded from Defender.

Protocol 18 remains compatible with v0.3.17-dev. Existing pairings carry over.
The cause of any individual discovery failure depends on the device and network.
