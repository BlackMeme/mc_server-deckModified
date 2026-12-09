#!/usr/bin/env bash
# Safe, per-user installer for the Steam Deck.
# Never unlocks SteamOS, never uses sudo/pacman, and never compiles on the Deck.
set -euo pipefail

BUNDLE="${1:-}"
if [[ -z "$BUNDLE" || ! -f "$BUNDLE" ]]; then
  echo "Usage: bash install.sh /path/to/MC-Server-Deck.flatpak"
  echo "Download the SteamOS bundle from the GitHub Actions build artifact or release."
  exit 1
fi

if ! command -v flatpak >/dev/null 2>&1; then
  echo "Flatpak is unavailable. Open Discover in SteamOS and verify Flatpak support."
  echo "No system packages will be installed by this script."
  exit 1
fi

echo "Installing MC Server Deck for the current user only..."
flatpak remote-add --user --if-not-exists flathub https://flathub.org/repo/flathub.flatpakrepo
flatpak install --user --bundle --noninteractive "$BUNDLE"

echo
echo "Installation complete."
echo "Open MC Server Deck from the Applications menu."
echo "To use it in Gaming Mode: Steam > Games > Add a Non-Steam Game."
echo "Minecraft data remains in your home directory; this installer does not erase it."
