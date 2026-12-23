// The patches a page that asks for them is sent (fleet/PROTOCOL.md, "patch"), as the
// coordinator makes them (src/fleet/coord/snapshot.rs): the same depth and the same rule for
// an object or an array that changed shape.

type Path = (string | number)[];

const DEPTH = 3;

function isObject(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

/** The values to put in `before` to have `after`, or null when the state's own keys changed and it must be sent whole. */
export function patchOf(before: Record<string, unknown>, after: Record<string, unknown>): [Path, unknown][] | null {
  const set: [Path, unknown][] = [];
  const walk = (a: unknown, b: unknown, path: Path): void => {
    if (JSON.stringify(a) === JSON.stringify(b)) return;
    if (path.length < DEPTH) {
      if (Array.isArray(a) && Array.isArray(b) && a.length === b.length) {
        b.forEach((v, i) => walk(a[i], v, [...path, i]));
        return;
      }
      if (isObject(a) && isObject(b) && sameKeys(a, b)) {
        for (const k of Object.keys(b)) walk(a[k], b[k], [...path, k]);
        return;
      }
    }
    set.push([path, b]);
  };
  if (!sameKeys(before, after)) return null;
  walk(before, after, []);
  return set;
}

function sameKeys(a: Record<string, unknown>, b: Record<string, unknown>): boolean {
  const keys = Object.keys(a);
  return keys.length === Object.keys(b).length && keys.every((k) => Object.hasOwn(b, k));
}
