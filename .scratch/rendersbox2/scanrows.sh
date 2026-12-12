#!/bin/bash
# scanrows.sh: private-value scan of the untracked rows in the records checkout.
cd /home/ubuntu/src/fcvm-bench-records
mapfile -t F < <(git ls-files -o --exclude-standard)
echo "files ${#F[@]}"; du -ch "${F[@]}" | tail -1
echo "-- named patterns:"; grep -lE 'ip-[0-9]+-[0-9]+|i-0[0-9a-f]{8}|ec2\.internal|compute\.amazonaws|boot_id|us-east-|ubuntu@' "${F[@]}" | head
echo "-- IPv4:"; cat "${F[@]}" | grep -aoE '\b([0-9]{1,3}\.){3}[0-9]{1,3}\b' | sort | uniq -c | sort -rn | head
echo "-- paths:"; cat "${F[@]}" | grep -aoE '/home/[a-z]+|/mnt/work[^"]*' | sort | uniq -c | head
echo "-- old campaign, same scan of IPv4 for comparison:"; cat bench/chromium/results/renders-20261128/search-a/renders.jsonl | grep -aoE '\b([0-9]{1,3}\.){3}[0-9]{1,3}\b' | sort | uniq -c | head
