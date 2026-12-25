# Windows sign-in screen, UAC and Ctrl+Alt+Del

An ordinary program can't see or control the Windows sign-in screen, the lock
screen or administrator (UAC) prompts. OpenDesk has an opt-in Windows service
for that: "Run OpenDesk at the Windows sign-in screen", in Settings under
Access. It needs unattended access, since nobody can approve a connection at
the sign-in screen, and an administrator has to approve setting it up.

The code cross-compiles and its platform-neutral parts have tests. The Windows
parts still need the manual tests at the end of this page.

## What runs

- `OpenDeskSignIn` is a `LocalSystem` service. It starts a host in the console
  session and starts it again when the session changes or the host stops. The
  host ends with the service. After six quick stops in a row the service stops
  too, so that the app can host again; it tries afresh at the next restart of
  Windows or with "Update service".
- The service host captures with `SecureDesktopCapturer`
  (`crates/host-core/src/capture/secure_desktop.rs`), which follows the
  sign-in, lock and UAC desktops. So do the threads that inject input, read the
  cursor and block local input in privacy mode
  (`crates/host-core/src/desktop.rs`): Windows ignores input from a thread on
  another desktop. Keys and buttons held during a switch are released.
- It hosts under the same device ID as the app of the user who set it up. The
  app stops hosting while the service runs and starts again when it is gone,
  so only one of them registers. Home then shows "Hosted by the sign-in
  service". The session password shown in the app doesn't work meanwhile; the
  unattended access password does.

The code is in `viewer/src-tauri/src/windows_service.rs` and the folder next to
it: `setup.rs` holds what doesn't depend on Windows, `platform.rs` the rest.

## Ctrl+Alt+Del

Only a service may simulate it, so the host asks the service, which calls
`SendSAS`. Windows also wants the policy "Disable or enable software Secure
Attention Sequence" to allow services, and by default it isn't configured. Then
the service allows it for about half a second and removes the setting again,
at its next start if it was interrupted. A policy that is set is never changed.
If it leaves services out, viewers aren't offered Ctrl+Alt+Del, Settings says
so, and a request is logged as failed. Group Policy's "Disabled" leaves nothing
in the registry, so it looks like "Not configured"; to forbid it, choose
"Enabled" with "None".

`SendSAS` reports nothing back. "Sent" in the session log means Windows was
asked while the policy allowed it.

## Its own folder

Everything the service uses is in `%ProgramData%\OpenDesk`, which only SYSTEM
and Administrators can open:

- `bin\OpenDesk.exe`, a copy of the app. The setup program puts OpenDesk
  in the user's own folder, where any program of theirs could replace it, so
  the service never runs that one.
- `config.json` and `secrets.json`: the device ID, its registration token, the
  unattended access password and 2FA secret, and the settings that apply to
  incoming connections. Secrets are also encrypted for this computer.
- In a company, `company.json` and the log entries still to be sent.
- Logs, recordings and the session log of the service.
  `logs\service-starts.log` has why a host didn't start and how it ended.

The helper, the service and its host each check the folder before using it:
owner, permissions, and that nothing in it is a link. A folder that fails, for
example one made in advance by another user, is renamed to
`OpenDesk.untrusted-...` when the service is set up and never read.

The service reads nothing from a user's folder. When a viewer opens, sends or
fetches files, that work runs with the rights of the person signed in to
Windows, and is refused while nobody is.

## Changing it

Only an administrator can change what the service uses. The app writes the new
settings to an encrypted file and starts a helper that asks for approval. What
was approved includes a checksum of that file, so replacing it afterwards makes
the helper refuse it. When joining a company the approval comes first, and the
helper recognises the file by a one-time key instead. The app only joins once
the helper has said that it is waiting, which also works when the administrator
uses another account. If it can't, neither the device nor the service changes.

Each setup has a random number, on the service's command line and in the
settings of the user who did it. That is how the app and the uninstaller tell
their own service from one that another account has set up since.

- A new device ID, unattended password or 2FA secret goes to the service first.
  If the prompt is declined, nothing changes in the app either.
- Turning unattended access off removes the service.
- Other settings, such as allowed hours or relays, don't ask each time. Settings
  says that the service still uses the old ones and offers "Update service".
- The same button appears after an app update, since the service has its own
  copy of the app.

A service set up by a release that still ran the app from the install folder
stops by itself after the app is updated. Settings asks to update it.

## In a company

The service follows the company by itself: it syncs, fetches relay passes,
enforces the company's settings, and sends its own log entries. If it can't
read the company's settings, it refuses connections. When the company removes
the device, the service forgets the company as the app does.

Joining a company with the service on asks for the administrator first, so
declining leaves the device out of the company. After leaving, OpenDesk asks
again to update the service. If that is declined, the service finds out at its
next sync that the device was removed.

If the service was set up from another Windows account, joining takes it over
or turns it off. It can't stay on outside the company's settings.

## Installing another version and uninstalling

Running a newer setup program by hand and letting it uninstall the old version
first asks whether to keep the service; Yes is the default. Picking "Uninstall"
in the setup program of the installed version asks the same, because the two
look alike to the uninstaller: choose No there.

The normal setup program (`-setup.exe`) removes the service when OpenDesk is
uninstalled, with an administrator prompt, if that user set it up. The MSI
package doesn't, so turn the setting off first. To remove a service that was
left behind, run as an administrator:

```
sc stop OpenDeskSignIn
sc delete OpenDeskSignIn
```

Then delete `%ProgramData%\OpenDesk`. It may hold recordings.

## Known limits

- Only the console session is served, not Remote Desktop sessions.
- The helper starts from the user's install folder, and copies the app from
  there. A program that already runs as that user could swap the file until the
  helper has opened it, which it does as soon as it starts; it holds it until
  the copy is made. The prompt shows an unknown publisher while builds are
  unsigned.
- Virtual displays added by a viewer stay if the host is stopped mid-session.

## Manual tests

Use a disposable Windows 10 or 11 PC or VM with two accounts, one without
administrator rights, and a second device to connect from. Repeat 1 to 3 with
the MSI.

1. Install, set an unattended password, turn the service on, approve. The
   device ID stays the same and Home shows "Hosted by the sign-in service".
2. Connect during each of: signed out, locked, a UAC prompt, right after a
   reboot. Check picture, mouse, keyboard and Ctrl+Alt+Del, and sign in.
3. Turn the service off. The app hosts again within about 15 seconds, and
   `sc query OpenDeskSignIn` finds nothing.
4. Decline the prompt when turning it on, changing the ID, the password and
   2FA, and joining a company. Nothing changes, in the app or for viewers.
5. Approve the same changes. The old password and ID stop working, the new ones
   work while signed out.
6. In a company: join with the service on, connect while signed out, and check
   that the console shows the session. Change a setting in the console and
   check that the service follows it. Remove the device in the console and
   check that the service drops the company's relays and settings.
7. Leave the company, once approving and once declining the prompt.
8. As the second account, before turning the service on, create
   `%ProgramData%\OpenDesk` with a `config.json`, and again as a junction to
   another folder. Turning it on sets the folder aside and doesn't use it.
9. As the second account, confirm that `%ProgramData%\OpenDesk` can't be opened,
   and that Settings says the service was set up from another account.
10. Switch users while connected. The viewer reconnects and sees the new user.
11. Send, fetch and browse files while signed in: new files belong to that user
    and other users' folders are refused. While signed out all of it is refused.
12. Update from a release with the old service: Settings asks to update it.
    Update again to a newer build: "Update service" appears and works.
13. Kill the host process in Task Manager. The service starts it again.
14. Uninstall. The service and `%ProgramData%\OpenDesk\bin` are gone.
15. As the account without administrator rights, turn the service on, change
    the password and join a company, each with the other account's name and
    password in the prompt. Once enter a wrong password first and once cancel:
    the device doesn't join and the service stays as it was.
16. With the service on, run a newer `-setup.exe` by hand, once uninstalling
    the old version first (keep the service) and once not. The service still
    works and Settings offers "Update service". Then run the same version
    again, pick "Uninstall" and answer No: the service is gone.
17. Make the host crash: as an administrator, end the
    `--opendesk-service-host` process each time it comes back. After the sixth
    time the service is stopped, the app hosts again, and
    `logs\service-starts.log` lists every end with its exit code.
18. Ctrl+Alt+Del with the policy not configured: it works signed in, locked and
    signed out, and `SoftwareSASGeneration` under
    `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System` is
    gone afterwards. With the policy set to "None": viewers aren't offered it,
    Settings says why, and the value is untouched.
19. While connected, hold Shift and a mouse button and lock the computer from
    another keyboard. Nothing stays held on the lock screen. Try pen and touch
    from a tablet on the lock screen as well.
20. Turn privacy mode on and off while signed in, and on while locking and
    unlocking. The local keyboard and mouse stay blocked, the viewer's keep
    working, and turning it off gives them back.
21. Copy files in Explorer while connected and paste them on the viewer. Lock,
    sign out and connect again: no copied files are offered.
