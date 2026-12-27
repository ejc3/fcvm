#!/bin/bash
# the HTTP service, warmed with one picture, then the snapshot
blood-browser serve --port 9222 --workers 4 & P=$!
body='{"html":"<h1>warm</h1><p>text","width":1280,"height":800}'
for i in $(seq 1 100); do
  if exec 3<>/dev/tcp/127.0.0.1/9222; then
    printf 'POST /v1/screenshot HTTP/1.1\r\nHost: 127.0.0.1:9222\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: %d\r\n\r\n%s' ${#body} "$body" >&3
    head -1 <&3 | grep -a 200 && touch /tmp/ready && break
  fi 2>/dev/null; sleep .1
done
wait $P
