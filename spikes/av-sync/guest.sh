#!/bin/bash
# SPDX-License-Identifier: GPL-2.0-only WITH LicenseRef-limina-exception
# Copyright © 2026 Gustavo Noronha Silva
# In the guest: play one clip on the seated desktop, fullscreen, until it ends or `guest.sh stop`.
# usage: guest.sh firefox|chromium|showtime|mpv|ffplay <clip> [hw|sw]
set -u
cd ~/av-sync || exit 1
systemctl --user stop av-sync.service 2>/dev/null
systemctl --user reset-failed av-sync.service 2>/dev/null
[ "$1" = stop ] && exit 0
player=$1 clip=$PWD/$2 how=${3:-hw}
: > player.log
env=()
# The one switch every VA-API client obeys: a driver that is not there.
[ "$how" = sw ] && env+=(--setenv=LIBVA_DRIVER_NAME=none --setenv=GST_PLUGIN_FEATURE_RANK=vavp9dec:0,vaav1dec:0,vah264dec:0)
cat > play.html <<P
<!doctype html><title>av-sync</title>
<style>html,body{margin:0;background:#000;overflow:hidden;cursor:none}video{width:100vw;height:100vh;object-fit:contain}</style>
<video src="$2" autoplay></video>
P
case $player in
firefox)
  profile=$(mktemp -d)   # a fresh one each time, gone with the guest's /tmp
  cat > "$profile/user.js" <<P
user_pref("media.autoplay.default", 0);
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("datareporting.policy.dataSubmissionEnabled", false);
user_pref("browser.aboutwelcome.enabled", false);
user_pref("browser.sessionstore.resume_from_crash", false);
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
user_pref("trailhead.firstrun.didSeeAboutWelcome", true);
user_pref("termsofuse.bypassNotification", true);
P
  env+=("--setenv=MOZ_LOG=PlatformDecoderModule:4,sync" "--setenv=MOZ_LOG_FILE=$PWD/player.log")
  cmd=(firefox --no-remote --profile "$profile" --kiosk "file://$PWD/play.html") ;;
chromium)
  # Ozone on Wayland, and no first-run page. VA-API only where Chromium offers it.
  flags=(--ozone-platform=wayland --no-first-run --user-data-dir="$(mktemp -d)" --autoplay-policy=no-user-gesture-required --password-store=basic)
  [ "$how" = sw ] && flags+=(--disable-accelerated-video-decode) || flags+=(--enable-features=AcceleratedVideoDecodeLinuxGL)
  cmd=(chromium-browser "${flags[@]}" --kiosk "file://$PWD/play.html") ;;
showtime) cmd=(showtime "$clip") ;;
mpv) cmd=(mpv --fs --no-config --vo=gpu --gpu-api=opengl "--hwdec=$([ "$how" = hw ] && echo vaapi || echo no)" "--log-file=$PWD/player.log" "$clip") ;;
ffplay) cmd=(ffplay -fs -autoexit "$clip") ;;
esac
va=$(sed -n 's/^LIBVA_DRIVERS_PATH=//p' /etc/environment.d/*limina-va* 2>/dev/null)
[ -n "$va" ] && env+=("--setenv=LIBVA_DRIVERS_PATH=$va")
systemd-run --user --quiet --unit=av-sync ${env[@]+"${env[@]}"} -- "${cmd[@]}"
# A session nobody has touched since login sits in the overview, which shrinks the window.
for _ in 1 2 3 4; do
  gdbus call --session --dest org.gnome.Shell --object-path /org/gnome/Shell \
    --method org.freedesktop.DBus.Properties.Set org.gnome.Shell OverviewActive '<false>' >/dev/null 2>&1
  sleep 0.5
done
