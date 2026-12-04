# Headless GNOME Wayland Setup

On Linux servers without an attached monitor, `stream-host-linux` can capture a virtual GNOME Mutter Wayland display with hardware GPU compositing and zero consent popups.

## 1. Enable Hardware DRM/KMS Access

Ensure the user running the session belongs to the `video` and `render` groups:

```bash
sudo usermod -aG video,render "$USER"
```

On NVIDIA GPUs, Mutter requires DRM kernel mode setting (`nvidia-drm.modeset=1`) to composite on the hardware GPU. If `/sys/module/nvidia_drm/parameters/modeset` reports `N`, create a modprobe override and reload or reboot:

```bash
echo "options nvidia-drm modeset=1" | sudo tee /etc/modprobe.d/zzz-nvidia-drm-modeset1.conf
```

## 2. Install the Systemd User Units

```bash
install -Dm644 contrib/systemd/headless-gnome-wayland.service ~/.config/systemd/user/
install -Dm644 contrib/systemd/stream-host-linux.service ~/.config/systemd/user/
```

Configure `stream-host-linux.service` to depend on `headless-gnome-wayland.service` and pass `WAYLAND_DISPLAY=wayland-0` (along with `--backend mutter` or `--backend wayland`), then enable both units:

```bash
systemctl --user daemon-reload
systemctl --user enable --now headless-gnome-wayland.service stream-host-linux.service
```

## 3. Verify GPU Compositing

Check that Mutter created `Meta-0` at the configured virtual resolution (`2560x1600@60` by default) and that `stream-host-linux` detects it:

```bash
journalctl --user -u stream-host-linux.service -n 20 --no-pager
```
