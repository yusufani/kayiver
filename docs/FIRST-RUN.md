# First run on macOS and Windows

1. Download both apps from [GitHub Releases](https://github.com/yusufani/kayiver/releases).
   On an Apple silicon Mac, open the DMG and drag Kayıver to Applications. Open the
   Windows EXE and look for Kayıver in the notification area, including the hidden icons.
2. On the Mac, allow **Accessibility** and **Input Monitoring** for Kayıver in
   **System Settings → Privacy & Security**. If macOS asks for **Local Network**
   access, allow it there as well. Reopen Kayıver after changing permissions.
3. Open the layout editor on both computers. On the Mac, select **+ Device
   → Generate 6-Digit PIN (Host)** and leave the panel open.
4. On Windows, select **+ Device**. Select the Mac if it appears. Otherwise use
   **Scan local network** or type the address shown on the Mac, such as
   `192.168.1.25:24817`. Enter the six-digit PIN and select **Join**.
5. Match the screen positions to your desk in the layout editor, save, and
   move the pointer across the shared edge.

## Windows cannot find the Mac

- Generate the PIN on the Mac first, then scan again on Windows. You can
  pair by entering the Mac's address even if automatic discovery is unavailable.
- If IP pairing also fails, use the Mac's Wi-Fi or Ethernet address from
  **System Settings → Network**. Check that both devices are on the same
  local network and that a guest network, VPN, or Wi-Fi client isolation
  rule is allowing local device-to-device connections.
- With the PIN panel open on the Mac, check the connection from Windows
  PowerShell. Replace the example address and port with the ones shown on the Mac:

  ```powershell
  Test-NetConnection 192.168.1.25 -Port 24817
  ```

  If `TcpTestSucceeded` is `False`, check the Mac firewall's incoming
  connections setting for Kayıver and local network reachability. If it is
  `True`, generate a fresh PIN and retry with the same address and port.
