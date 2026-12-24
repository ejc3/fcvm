#!/bin/bash
# The first screen's video, shown while the GPU hosts are off: rendered ahead of time from the
# shots in fleet/media/shots, each frame alone at many samples a pixel.
#
#   render-reel.sh frames RENDERER FRAMES I/N   part I of N (from 0) of every shot, one part per GPU
#   render-reel.sh encode FRAMES OUT            the files and wall-reel.json, from the frames
#
# Commit what encode writes to fleet/web/public/media.
#
# frames runs where `fleet-renderer` and a GPU are; run again, it draws only the missing
# frames. encode needs ffmpeg with libsvtav1 and libx264, and no GPU.
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
SHOTS=${SHOTS:-$here/media/shots}
SECS=6        # a shot's length
FADE=0.7      # one shot dissolves into the next, and the last into the first
H=${H:-2160} SPP=${SPP:-128}
LIMIT=$((25 * 1024 * 1024))   # a Cloudflare static asset must be smaller

case ${1:-} in
frames)
  for s in "$SHOTS"/*.json; do
    d=$3/$(basename "$s" .json); mkdir -p "$d"
    "$2" reel "$d" --scene "$s" --secs $SECS --h "$H" --spp "$SPP" --part "$4"
  done;;
encode)
  in=$2 out=$3; mkdir -p "$out"
  shots=("$in"/*/); n=${#shots[@]} frames=$((SECS * 30)); args=()
  for d in "${shots[@]}" "${shots[0]}"; do
    have=$(find "$d" -name '*.ppm' | wc -l)
    [ "$have" = $frames ] || { echo "$d holds $have frames, not $frames" >&2; exit 1; }
    args+=(-framerate 30 -i "$d%05d.ppm")
  done
  # The loop is closed: it opens FADE into the first shot, where the last dissolve ends.
  len=$(awk "BEGIN{print $n * ($SECS - $FADE)}")
  g="[0]trim=start=$FADE,setpts=PTS-STARTPTS[v0];[$n]trim=end=$FADE,setpts=PTS-STARTPTS[last];" prev=v0
  for i in $(seq 1 "$n"); do
    src=$([ "$i" = "$n" ] && echo last || echo "$i")
    at=$(awk "BEGIN{print $i * ($SECS - $FADE) - $FADE}")
    g+="[$prev][$src]xfade=transition=fade:duration=$FADE:offset=$at[v$i];"; prev=v$i
  done
  g+="[$prev]scale=out_color_matrix=bt709:out_range=tv,format=yuv420p[v]"
  ffmpeg -v error -y "${args[@]}" -filter_complex "$g" -map '[v]' -t "$len" -c:v libx264 -preset ultrafast -qp 8 \
    -colorspace bt709 -color_primaries bt709 -color_trc bt709 "$out/.master.mkv"
  ffmpeg -v error -y -i "$out/.master.mkv" -frames:v 1 -vf scale=-2:1080:flags=lanczos -q:v 3 "$out/wall-reel-poster.jpg"
  tag=(-colorspace bt709 -color_primaries bt709 -color_trc bt709 -movflags +faststart -an)
  av1() { ffmpeg -nostdin -v error -y -i "$out/.master.mkv" -vf "scale=-2:$1:flags=lanczos" -c:v libsvtav1 -preset 4 -b:v "$2" -g 150 -pix_fmt yuv420p10le "${tag[@]}" "$out/$3"; }
  h264() {  # 4 reference frames: with the preset's 5, 1080 lines is level 5.0, which some decoders refuse
    local log=$out/.pass-$1
    for p in 1 2; do
      ffmpeg -nostdin -v error -y -i "$out/.master.mkv" -vf "scale=-2:$1:flags=lanczos" -c:v libx264 -preset slow -profile:v high -refs 4 -b:v "$2" -maxrate "$3" -bufsize "$3" \
        -g 150 -pix_fmt yuv420p -pass $p -passlogfile "$log" "${tag[@]}" -f "$([ $p = 1 ] && echo null || echo mp4)" "$([ $p = 1 ] && echo /dev/null || echo "$out/$4")"
    done
  }
  set -m  # each encode in a process group of its own, which must not read the terminal (-nostdin)
  av1 2160 7000k wall-reel-2160.av1.mp4 & a=$!
  av1 1080 2600k wall-reel-1080.av1.mp4 & b=$!
  av1 720 1200k wall-reel-720.av1.mp4 & c=$!
  h264 1440 7500k 12000k wall-reel-1440.h264.mp4 & d=$!
  h264 1080 4500k 8000k wall-reel-1080.h264.mp4 & e=$!
  h264 720 2200k 4000k wall-reel-720.h264.mp4 & f=$!
  trap 'kill -- -$a -$b -$c -$d -$e -$f 2>/dev/null || true; wait' EXIT  # one that fails stops the others
  for _ in 1 2 3 4 5 6; do wait -n; done
  trap - EXIT
  set +m
  rm -f "$out"/.master.mkv "$out"/.pass-*
  # What the page reads (fleet/web/core/reel.ts). The largest size's H.264 is 1440 lines: at
  # 2160 it would not look as good in what one file may hold.
  mime() {
    local c l; read -r c l < <(ffprobe -v error -select_streams v -show_entries stream=codec_name,level -of csv=p=0 "$1" | tr , ' ')
    if [ "$c" = av1 ]; then printf 'video/mp4; codecs="av01.0.%02dM.10"' "$l"; else printf 'video/mp4; codecs="avc1.6400%02x"' "$l"; fi
  }
  tiers='[]'
  for t in "720 wall-reel-720.av1.mp4 wall-reel-720.h264.mp4" "1080 wall-reel-1080.av1.mp4 wall-reel-1080.h264.mp4" \
    "2160 wall-reel-2160.av1.mp4 wall-reel-1440.h264.mp4"; do
    read -r height a b <<< "$t"
    bytes=$(stat -c %s "$out/$a" "$out/$b" | sort -n | tail -n 1)
    tiers=$(jq -c --argjson h "$height" --argjson bps "$(awk "BEGIN{printf \"%d\", $bytes * 8 / $len}")" \
      --arg a "$a" --arg at "$(mime "$out/$a")" --arg b "$b" --arg bt "$(mime "$out/$b")" \
      '. + [{height:$h, bps:$bps, files:[{src:$a, type:$at}, {src:$b, type:$bt}]}]' <<< "$tiers")
  done
  jq -nc --argjson at "$(date +%s)000" --argjson d "$len" --argjson t "$tiers" \
    '{kind:"rendered", recorded_at:$at, duration_s:$d, measured:null, poster:"wall-reel-poster.jpg", tiers:$t}' > "$out/wall-reel.json"
  printf 'WEBVTT\n\n00:00.000 --> %02d:%06.3f\nA flight over the wall'"'"'s world, drawn ahead of time by the same renderer: a forest lake under snow peaks, a sea of clouds, a fjord and the last sun over water.\n' $(awk "BEGIN{print int($len / 60), $len % 60}") > "$out/wall-reel.vtt"
  for m in "$out"/*.mp4; do
    [ "$(stat -c %s "$m")" -lt $LIMIT ] || { echo "$m is not under $LIMIT bytes" >&2; exit 1; }
  done
  ls -l "$out";;
*) sed -n '2,14p' "$0"; exit 2;;
esac
