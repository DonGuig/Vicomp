# Test assets

Media files here are **git-ignored** (see `/.gitignore`) — don't commit clips.

For sync QA, generate timecode/counter burn-in clips locally with the user's
ffmpeg, e.g.:

```sh
# 10s, 25fps, with a frame counter + timecode burned in
ffmpeg -f lavfi -i "testsrc2=size=1280x720:rate=25:duration=10" \
  -vf "drawtext=text='%{n}':fontsize=72:x=20:y=20:fontcolor=white, \
       drawtext=text='%{pts\\:hms}':fontsize=48:x=20:y=110:fontcolor=yellow" \
  -pix_fmt yuv420p -c:v libx264 assets/counter_25fps.mp4
```

Point the decode integration test at any clip:

```sh
VICOMP_TEST_CLIP=assets/counter_25fps.mp4 \
  cargo test -p vicomp-decode --test ffmpeg_decode -- --nocapture
```
