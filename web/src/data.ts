/** The JSON the figures fetch, built from the repository. Each file is emitted under /data/ with its hash. */
import { Engine, ship, type Detection } from "./engine";
import { corpus, mcpTools, rules, version, type Fixture } from "./facts";
import robot from "./data/robot.json";
import { fleetSessions } from "./sessions";

export const shipped = ship(rules);

/** Each recorded detection beside the port's: a rule that fires twice is paired match by match, in order. */
export function pair(expect: Fixture["expect"], got: Detection[]) {
  const used = new Map<string, number>();
  return expect.map((e) => {
    const k = used.get(e.rule_id) ?? 0;
    used.set(e.rule_id, k + 1);
    return [e, got.filter((d) => d.rule.id === e.rule_id)[k]!] as const;
  });
}

/** How often the browser port agrees with the Rust engine's recorded answers on the corpus. */
export const parity = (() => {
  const engine = new Engine(shipped);
  let ids = 0;
  let exact = 0;
  const sorted = (o: Record<string, string> | undefined) => JSON.stringify(Object.entries(o ?? {}).sort());
  for (const f of corpus) {
    const got = engine.detect(f.text).detections;
    if (got.map((d) => d.rule.id).sort().join() !== f.expect.map((e) => e.rule_id).sort().join()) continue;
    ids++;
    const same = pair(f.expect, got).every(
      ([e, d]) => (e.matched_text === undefined || e.matched_text === d.matched) && sorted(e.extracted) === sorted(d.extracted),
    );
    if (same) exact++;
  }
  return { fixtures: corpus.length, ids, exact };
})();

export function siteData() {
  return {
    detect: {
      version,
      parity,
      rules: shipped,
      corpus: corpus.map((f) => ({
        id: `${f.agent}/${f.name}`,
        agent: f.agent,
        name: f.name,
        text: f.text,
        expect: f.expect.map((e) => e.rule_id),
      })),
    },
    robot: { ...robot, mcpTools },
    sessions: fleetSessions(),
  };
}
