#!/usr/bin/env bash
set -euo pipefail

BUNDLE="${1:-}"
if [[ -z "$BUNDLE" || ! -f "$BUNDLE" ]]; then
  echo "Usage: bash INSTALL-FLATPAK.sh /path/to/MC-Server-Deck.flatpak"
  exit 1
fi

if ! command -v flatpak >/dev/null 2>&1; then
  echo "Flatpak is not available. Open the Discover application in SteamOS and verify Flatpak support."
  echo "This installer will not use sudo, pacman, or modify SteamOS."
  exit 1
fi

flatpak remote-add --user --if-not-exists flathub https://flathub.org/repo/flathub.flatpakrepo
flatpak install --user --bundle --noninteractive "$BUNDLE"
echo
echo "MC Server Deck is installed for your user."
echo "Find it in the Applications menu, then use Steam > Add a Non-Steam Game to add it to Gaming Mode."
