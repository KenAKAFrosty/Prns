import "./native-mock";
import AsyncStorage from "@react-native-async-storage/async-storage";
import { prns_groups as groups, prns_groups_core as protocol, prns_groups_service as service } from "@prns/app-bindings";
import type { prns_identities_core as core } from "@prns/app-bindings";
import {
  SAVED_INPUT_VERSION, SavedInputUnreadable, captureInput, decodeSavedInput, discardUnreadableInput,
  inputIntent, intentFromJson, intentJson, loadInput, releaseInput,
} from "../../src/messaging/input";
import { deviceClock } from "../../src/messaging/clock";
import { UNREADABLE_PAGES_PER_READ, scanUnreadable } from "../../src/messaging/unreadable";
import type { Scan } from "../../src/messaging/unreadable";

const data = new Map<string, string>();
const bytes = (size: number, value = 1) => new Uint8Array(size).fill(value).buffer;
const identity: core.IdentityReference = { id: { incarnation: bytes(16), sequence: 1n }, publicHash: bytes(16, 2) };
const profile: groups.GroupProfile = { maxMembers: 256, maxRecordBodyBytes: 2054, maxPlaintextBytes: 16384,
  maxWireBytes: 65536, maxSnapshotBytes: 262144, maxEnrollmentFrameBytes: 524288 };
const group = bytes(32, 5);
const member = { id: bytes(16, 6), incarnation: 18446744073709551615n };
const every: groups.GroupIntent[] = [
  new groups.GroupIntent.Publish({ group, namespace: 7, schema: 0xffff_ffff, targets: new groups.GroupTargets.OtherMembers(), body: bytes(0) }),
  new groups.GroupIntent.Publish({ group, namespace: 1, schema: 2, targets: new groups.GroupTargets.Explicit([member]), body: bytes(3, 9) }),
  new groups.GroupIntent.Create({ title: "Café 👋", profile }),
  new groups.GroupIntent.Invite({ group, recipient: bytes(16, 7) }),
  new groups.GroupIntent.Respond({ invitation: bytes(32, 8), accept: false }),
  new groups.GroupIntent.CancelInvitation({ invitation: bytes(32, 8) }),
  new groups.GroupIntent.DismissInvitation({ invitation: bytes(32, 8) }),
  new groups.GroupIntent.RemoveMember({ group, member }),
  new groups.GroupIntent.Leave({ group }),
  new groups.GroupIntent.Close({ group }),
  new groups.GroupIntent.DeleteLocal({ group }),
];
function client(saved: groups.GroupOperation | undefined = undefined) {
  return { identity: jest.fn(async () => identity.publicHash), operation: jest.fn(async () => saved) } as unknown as groups.ClientLike;
}
beforeEach(() => {
  data.clear(); jest.clearAllMocks();
  jest.mocked(groups.createRequestId).mockReturnValue(bytes(32, 4));
  jest.mocked(AsyncStorage.getItem).mockImplementation(async (key) => data.get(key) ?? null);
  jest.mocked(AsyncStorage.setItem).mockImplementation(async (key, value) => { data.set(key, value); });
  jest.mocked(AsyncStorage.removeItem).mockImplementation(async (key) => { data.delete(key); });
});

describe("saved group action, format 3", () => {
  test("every intent variant survives app-owned JSON and a stored round trip", () => {
    expect(new Set(every.map((intent) => intent.tag)).size).toBe(Object.keys(groups.GroupIntent_Tags).length);
    for (const intent of every) {
      const json = intentJson(intent);
      expect(intentFromJson(JSON.parse(JSON.stringify(json)))).toEqual(intent);
      const input = captureInput(identity, intent);
      expect(input.version).toBe(SAVED_INPUT_VERSION);
      expect(decodeSavedInput(input.identity, JSON.stringify(input))).toEqual(input);
      expect(inputIntent(input)).toEqual(intent);
    }
  });

  test("unknown kinds, extra keys and out-of-range numbers are unreadable", () => {
    const bad: unknown[] = [
      { kind: "rename", group: "00" },
      { kind: "leave", group: "05".repeat(32), extra: true },
      { kind: "leave", group: "0G" },
      { kind: "removeMember", group: "05".repeat(32), member: { id: "06", incarnation: "18446744073709551616" } },
      { kind: "removeMember", group: "05".repeat(32), member: { id: "06", incarnation: 1 } },
      { kind: "publish", group: "05", namespace: -1, schema: 0, targets: { kind: "otherMembers" }, body: "" },
      { kind: "respond", invitation: "08", accept: "yes" },
    ];
    for (const value of bad) expect(() => intentFromJson(value)).toThrow(SavedInputUnreadable);
  });

  test("another version is refused safely, kept, and only removed when the person discards it", async () => {
    const input = captureInput(identity, every[8]!);
    const key = `prns.app.v1.group-input.${input.identity}`;
    for (const version of [2, 4, undefined]) {
      const raw = JSON.stringify({ ...input, version });
      data.set(key, raw);
      const refusal = loadInput(identity);
      await expect(refusal).rejects.toBeInstanceOf(SavedInputUnreadable);
      await expect(refusal).rejects.toMatchObject({ version });
      expect(data.get(key)).toBe(raw);
      await discardUnreadableInput(identity);
      expect(data.has(key)).toBe(false);
    }
  });

  test("a readable action cannot be discarded as unreadable", async () => {
    const input = captureInput(identity, every[8]!);
    const key = `prns.app.v1.group-input.${input.identity}`;
    data.set(key, JSON.stringify(input));
    await expect(discardUnreadableInput(identity)).rejects.toThrow("can be read again");
    expect(data.get(key)).toBe(JSON.stringify(input));
    await expect(discardUnreadableInput({ ...identity, id: { ...identity.id, sequence: 2n } })).resolves.toBeUndefined();
  });

  test("discarding an unsent action removes it only when no saved result exists", async () => {
    const input = captureInput(identity, every[3]!);
    const key = `prns.app.v1.group-input.${input.identity}`;
    data.set(key, JSON.stringify(input));
    const saved = { request: { id: bytes(32, 4), intent: every[3]! } } as unknown as groups.GroupOperation;
    await expect(releaseInput(client(saved), identity, input)).rejects.toThrow("saved result is available");
    expect(data.has(key)).toBe(true);
    await releaseInput(client(), identity, input);
    expect(data.has(key)).toBe(false);
  });
});

test("the group clock is the unsynchronised wall clock, unknown before 1970", () => {
  expect(deviceClock(1_700_000_000_999)).toEqual(new protocol.GroupClockReading.Trusted({ lower: 1_700_000_000n, upper: 1_700_000_000n }));
  expect(deviceClock(-1)).toEqual(new protocol.GroupClockReading.Unknown());
  expect(deviceClock(Number.NaN)).toEqual(new protocol.GroupClockReading.Unknown());
});

describe("unreadable messages", () => {
  const token = (position: bigint) => ({ group, incarnation: bytes(24, 3), position });
  const change = (kind: service.GroupChangeKind) => ({ cursor: {}, operation: {}, kind });
  const unreadable = (reason: protocol.GroupUnreadableReason) =>
    change(new service.GroupChangeKind.Unreadable({ envelope: bytes(32, 9), reason }));
  const empty = (): Scan => ({ cursor: undefined, count: 0, reasons: new Set() });
  const signal = new AbortController().signal;

  test("are counted with their reasons rather than dropped", async () => {
    const changes = jest.fn()
      .mockResolvedValueOnce({ changes: [unreadable(protocol.GroupUnreadableReason.KeyConsumed), change(new service.GroupChangeKind.Rejected({} as never))],
        next: token(2n), head: token(3n), historyPruned: false })
      .mockResolvedValueOnce({ changes: [unreadable(protocol.GroupUnreadableReason.GenerationGap)], next: token(3n), head: token(3n), historyPruned: false });
    const { scan, caughtUp } = await scanUnreadable({ changes } as unknown as groups.ClientLike, group, empty(), signal);
    expect(caughtUp).toBe(true);
    expect(scan.count).toBe(2);
    expect([...scan.reasons]).toEqual([protocol.GroupUnreadableReason.KeyConsumed, protocol.GroupUnreadableReason.GenerationGap]);
    expect(changes.mock.calls[1]![1]).toEqual(token(2n));
  });

  test("a pruned feed restarts the count from what is retained", async () => {
    const changes = jest.fn().mockResolvedValue({ changes: [unreadable(protocol.GroupUnreadableReason.StateFull)], next: token(9n), head: token(9n), historyPruned: true });
    const before: Scan = { cursor: token(4n), count: 5, reasons: new Set([protocol.GroupUnreadableReason.KeyConsumed]) };
    const { scan } = await scanUnreadable({ changes } as unknown as groups.ClientLike, group, before, signal);
    expect(scan.count).toBe(1);
    expect([...scan.reasons]).toEqual([protocol.GroupUnreadableReason.StateFull]);
  });

  test("one refresh reads a bounded number of pages and continues later", async () => {
    let position = 0n;
    const changes = jest.fn(async () => ({ changes: [], next: token(++position), head: token(1000n), historyPruned: false }));
    const { scan, caughtUp } = await scanUnreadable({ changes } as unknown as groups.ClientLike, group, empty(), signal);
    expect(caughtUp).toBe(false);
    expect(changes).toHaveBeenCalledTimes(UNREADABLE_PAGES_PER_READ);
    expect(scan.cursor).toEqual(token(BigInt(UNREADABLE_PAGES_PER_READ)));
  });
});
