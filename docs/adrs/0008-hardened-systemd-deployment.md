# Hardened systemd unit with dedicated service account

Status: accepted

The shipped `cam-recorder.service` runs as an unprivileged `camrecorder` user with
supplementary `video` and `audio` groups, `ProtectSystem=strict`, `PrivateTmp=true`,
`NoNewPrivileges=true`, `UMask=0077`, and write access confined to `ReadWritePaths` for the
recording directory. The capture and ALSA libraries are loaded in-process; no external
privileged helpers are invoked other than `ffmpeg` under the same unprivileged account.

**Considered options**

- Running as root or in the user's desktop session: simpler device access, but vastly larger
  blast radius for a network-exposed daemon.
- udev rules granting device access to a dedicated group: more invasive host setup; the
  supplementary groups cover the common `video`/`audio` setup and can be adapted locally.

**Consequences**

- Deployments on hosts without `video`/`audio` groups or with PipeWire-only sound must adapt
  group membership and `ReadWritePaths` to their environment.
- The storage directory is created with mode `0700` so recordings are not readable by other
  local users.
