// Which of a VMM's mappings are the guest's memory, from the text of /proc/PID/maps and the memory's size.
export function guestBounds(mapsText, bytes) {
  const maps = mapsText.split('\n').map((l) => /^([0-9a-f]+)-([0-9a-f]+) \S+ ([0-9a-f]+) (\S+ \d+)\s*(.*)$/.exec(l)).filter(Boolean)
    .map((m) => ({ a: parseInt(m[1], 16), z: parseInt(m[2], 16), off: parseInt(m[3], 16), file: m[4], name: m[5] }));
  // Free page reporting puts anonymous memory over parts of the file's one mapping, its end included: the pieces that still name
  // the file say where it starts, and its length is the guest's memory.
  const mapped = new Map();
  for (const m of maps) if (/memfd|memory\.bin|memory-base|\/dev\/shm/.test(m.name)) mapped.set(m.file, (mapped.get(m.file) || 0) + m.z - m.a);
  const guest = [...mapped].sort((x, y) => y[1] - x[1])[0]?.[0], starts = new Set(maps.filter((m) => m.file === guest).map((m) => m.a - m.off));
  if (starts.size !== 1) throw Error(`the guest memory's file is mapped at ${starts.size} places`);
  const [lo] = starts;
  return maps.filter((m) => m.a >= lo && m.z <= lo + bytes).map(({ a, z }) => ({ a, z }));
}
