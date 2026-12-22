#!/usr/bin/env bash
set -euo pipefail

CARD_LABEL="CamFrame"
VIDEO_NR=10

echo "Loading v4l2loopback kernel module (/dev/video${VIDEO_NR}: \"${CARD_LABEL}\")..."
if lsmod | grep -q '^v4l2loopback'; then
    echo "v4l2loopback is already loaded. Reloading with exclusive_caps=1..."
    sudo modprobe -r v4l2loopback
fi
sudo modprobe v4l2loopback devices=1 video_nr="${VIDEO_NR}" card_label="${CARD_LABEL}" exclusive_caps=1

if [[ "${1:-}" == "--persist" ]]; then
    echo "Configuring v4l2loopback to load automatically on boot..."
    echo "v4l2loopback" | sudo tee /etc/modules-load.d/v4l2loopback.conf > /dev/null
    echo "options v4l2loopback devices=1 video_nr=${VIDEO_NR} card_label=\"${CARD_LABEL}\" exclusive_caps=1" | sudo tee /etc/modprobe.d/v4l2loopback.conf > /dev/null
    echo "Saved /etc/modules-load.d/v4l2loopback.conf and /etc/modprobe.d/v4l2loopback.conf"
fi

echo "Done! Available video devices:"
ls -la /dev/video*
