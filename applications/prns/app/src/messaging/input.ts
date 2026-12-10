import AsyncStorage from "@react-native-async-storage/async-storage";
import { presentationEpoch, requirePresentationEpoch, serializePresentation } from "../runtime/presentation-storage";
import { prns_groups as groups, prns_groups_core as protocolValues } from "@prns/app-bindings";
import type { prns_identities_core as core } from "@prns/app-bindings";
import { identityKey } from "../identity-reference";
import { hex } from "../bytes";

/** The saved-input format this build writes and reads. */
export const SAVED_INPUT_VERSION = 3;
const MAX_SAVED_INPUT_CHARS = 262_144;

type Endpoint = { id: string; incarnation: string };
/** The app's own JSON form of a group intent. Byte strings are lowercase hex;
 * 64-bit numbers are decimal strings. It does not depend on the binding's
 * internal encoding, so a regenerated binding cannot reinterpret it. */
export type IntentJson =
  | { kind: "publish"; group: string; namespace: number; schema: number;
      targets: { kind: "otherMembers" } | { kind: "explicit"; endpoints: Endpoint[] }; body: string }
  | { kind: "create"; title: string; profile: groups.GroupProfile }
  | { kind: "invite"; group: string; recipient: string }
  | { kind: "respond"; invitation: string; accept: boolean }
  | { kind: "cancelInvitation" | "dismissInvitation"; invitation: string }
  | { kind: "removeMember"; group: string; member: Endpoint }
  | { kind: "leave" | "close" | "deleteLocal"; group: string };

/** One immutable form awaiting native acknowledgement, never an action/result journal. */
export type SavedInput = Readonly<{ version: 3; identity: string; id: string; intent: IntentJson }>;
// Keep the storage location stable so an earlier encoded input is rejected by
// its envelope version, rather than accidentally treated as an absent request.
const prefix = "prns.app.v1.group-input.";

/** The saved action cannot be read by this build: it is damaged or was
 * written by another version. Storage is kept until the person discards it. */
export class SavedInputUnreadable extends Error {
  constructor(readonly version: unknown = undefined) {
    super(version !== undefined && version !== SAVED_INPUT_VERSION
      ? "An unsent group action was saved by another version of PRNS Chat and cannot be read. It has been kept unchanged; check your conversations, then discard it to continue."
      : "The saved group action cannot be read. It has been kept unchanged; do not repeat it with a new request.");
    this.name = "SavedInputUnreadable";
  }
}
const unreadable = () => new SavedInputUnreadable();

function serialized<T>(identity: string, run: () => Promise<T>, ticket = presentationEpoch()): Promise<T> {
  return serializePresentation(prefix + identity, run, ticket);
}
function bytes(value: unknown, allowEmpty = false): ArrayBuffer {
  if (typeof value !== "string" || !(allowEmpty && value === "" || /^(?:[0-9a-f]{2})+$/.test(value))) throw unreadable();
  return Uint8Array.from(value.match(/../g) ?? [], (part) => Number.parseInt(part, 16)).buffer;
}
function u32(value: unknown): number {
  if (typeof value !== "number" || !Number.isInteger(value) || value < 0 || value > 0xffff_ffff) throw unreadable();
  return value;
}
function u64(value: unknown): bigint {
  if (typeof value !== "string" || !/^(?:0|[1-9][0-9]{0,19})$/.test(value) || BigInt(value) > 0xffff_ffff_ffff_ffffn) throw unreadable();
  return BigInt(value);
}
function record(value: unknown, keys: readonly string[]): Record<string, unknown> {
  if (typeof value !== "object" || value === null || Array.isArray(value)) throw unreadable();
  const actual = Object.keys(value).sort();
  const expected = [...keys].sort();
  if (actual.length !== expected.length || actual.some((key, index) => key !== expected[index])) throw unreadable();
  return value as Record<string, unknown>;
}
const endpointJson = (value: protocolValues.GroupEndpoint): Endpoint => ({ id: hex(value.id), incarnation: value.incarnation.toString() });
function endpoint(value: unknown): protocolValues.GroupEndpoint {
  const fields = record(value, ["id", "incarnation"]);
  return { id: bytes(fields.id), incarnation: u64(fields.incarnation) };
}
const profileKeys = ["maxMembers", "maxRecordBodyBytes", "maxPlaintextBytes", "maxWireBytes", "maxSnapshotBytes", "maxEnrollmentFrameBytes"] as const;
function profile(value: unknown): groups.GroupProfile {
  const fields = record(value, profileKeys);
  return { maxMembers: u32(fields.maxMembers), maxRecordBodyBytes: u32(fields.maxRecordBodyBytes), maxPlaintextBytes: u32(fields.maxPlaintextBytes),
    maxWireBytes: u32(fields.maxWireBytes), maxSnapshotBytes: u32(fields.maxSnapshotBytes), maxEnrollmentFrameBytes: u32(fields.maxEnrollmentFrameBytes) };
}

/** The app-owned JSON form of an intent, with a fixed key order. */
export function intentJson(intent: groups.GroupIntent): IntentJson {
  const Tags = groups.GroupIntent_Tags;
  switch (intent.tag) {
    case Tags.Publish: {
      const value = intent.inner[0];
      return { kind: "publish", group: hex(value.group), namespace: value.namespace, schema: value.schema,
        targets: value.targets.tag === groups.GroupTargets_Tags.OtherMembers ? { kind: "otherMembers" }
          : { kind: "explicit", endpoints: value.targets.inner[0].map(endpointJson) },
        body: hex(value.body) };
    }
    case Tags.Create: {
      const value = intent.inner.profile;
      return { kind: "create", title: intent.inner.title, profile: { maxMembers: value.maxMembers, maxRecordBodyBytes: value.maxRecordBodyBytes,
        maxPlaintextBytes: value.maxPlaintextBytes, maxWireBytes: value.maxWireBytes, maxSnapshotBytes: value.maxSnapshotBytes,
        maxEnrollmentFrameBytes: value.maxEnrollmentFrameBytes } };
    }
    case Tags.Invite: return { kind: "invite", group: hex(intent.inner.group), recipient: hex(intent.inner.recipient) };
    case Tags.Respond: return { kind: "respond", invitation: hex(intent.inner.invitation), accept: intent.inner.accept };
    case Tags.CancelInvitation: return { kind: "cancelInvitation", invitation: hex(intent.inner.invitation) };
    case Tags.DismissInvitation: return { kind: "dismissInvitation", invitation: hex(intent.inner.invitation) };
    case Tags.RemoveMember: return { kind: "removeMember", group: hex(intent.inner.group), member: endpointJson(intent.inner.member) };
    case Tags.Leave: return { kind: "leave", group: hex(intent.inner.group) };
    case Tags.Close: return { kind: "close", group: hex(intent.inner.group) };
    case Tags.DeleteLocal: return { kind: "deleteLocal", group: hex(intent.inner.group) };
  }
}
/** Rebuild an intent from its JSON form. Anything else is unreadable. */
export function intentFromJson(value: unknown): groups.GroupIntent {
  const kind = typeof value === "object" && value !== null && "kind" in value ? value.kind : undefined;
  switch (kind) {
    case "publish": {
      const fields = record(value, ["kind", "group", "namespace", "schema", "targets", "body"]);
      const targetKind = typeof fields.targets === "object" && fields.targets !== null && "kind" in fields.targets ? fields.targets.kind : undefined;
      let targets: groups.GroupTargets;
      if (targetKind === "otherMembers") { record(fields.targets, ["kind"]); targets = new groups.GroupTargets.OtherMembers(); }
      else if (targetKind === "explicit") {
        const listed = record(fields.targets, ["kind", "endpoints"]).endpoints;
        if (!Array.isArray(listed)) throw unreadable();
        targets = new groups.GroupTargets.Explicit(listed.map(endpoint));
      } else throw unreadable();
      return new groups.GroupIntent.Publish({ group: bytes(fields.group), namespace: u32(fields.namespace), schema: u32(fields.schema), targets, body: bytes(fields.body, true) });
    }
    case "create": {
      const fields = record(value, ["kind", "title", "profile"]);
      if (typeof fields.title !== "string") throw unreadable();
      return new groups.GroupIntent.Create({ title: fields.title, profile: profile(fields.profile) });
    }
    case "invite": {
      const fields = record(value, ["kind", "group", "recipient"]);
      return new groups.GroupIntent.Invite({ group: bytes(fields.group), recipient: bytes(fields.recipient) });
    }
    case "respond": {
      const fields = record(value, ["kind", "invitation", "accept"]);
      if (typeof fields.accept !== "boolean") throw unreadable();
      return new groups.GroupIntent.Respond({ invitation: bytes(fields.invitation), accept: fields.accept });
    }
    case "cancelInvitation": return new groups.GroupIntent.CancelInvitation({ invitation: bytes(record(value, ["kind", "invitation"]).invitation) });
    case "dismissInvitation": return new groups.GroupIntent.DismissInvitation({ invitation: bytes(record(value, ["kind", "invitation"]).invitation) });
    case "removeMember": {
      const fields = record(value, ["kind", "group", "member"]);
      return new groups.GroupIntent.RemoveMember({ group: bytes(fields.group), member: endpoint(fields.member) });
    }
    case "leave": return new groups.GroupIntent.Leave({ group: bytes(record(value, ["kind", "group"]).group) });
    case "close": return new groups.GroupIntent.Close({ group: bytes(record(value, ["kind", "group"]).group) });
    case "deleteLocal": return new groups.GroupIntent.DeleteLocal({ group: bytes(record(value, ["kind", "group"]).group) });
    default: throw unreadable();
  }
}
/** A canonical text form of an intent, for comparing two intents. */
export function encodeIntent(intent: groups.GroupIntent): string {
  return JSON.stringify(intentJson(intent));
}
export function inputIntent(input: SavedInput): groups.GroupIntent {
  return intentFromJson(input.intent);
}
export function inputId(input: SavedInput): ArrayBuffer { return bytes(input.id); }
export function captureInput(identity: core.IdentityReference, intent: groups.GroupIntent, id = groups.createRequestId()): SavedInput {
  if (id.byteLength !== 32) throw unreadable();
  const input: SavedInput = Object.freeze({ version: 3 as const, identity: identityKey(identity), id: hex(id), intent: intentJson(intent) });
  if (JSON.stringify(input).length > MAX_SAVED_INPUT_CHARS) throw new Error("This form is too large to save safely.");
  return input;
}
export function sameInput(left: SavedInput, right: SavedInput): boolean {
  return left.version === right.version && left.identity === right.identity && left.id === right.id
    && JSON.stringify(left.intent) === JSON.stringify(right.intent);
}
/** Decode stored text. Anything but a canonical version-3 input for this identity is refused. */
export function decodeSavedInput(identity: string, value: string): SavedInput {
  // Bound parsing of damaged local input before decoding it.
  if (value.length > MAX_SAVED_INPUT_CHARS) throw unreadable();
  let data: unknown;
  try { data = JSON.parse(value); } catch { throw unreadable(); }
  const version = typeof data === "object" && data !== null && "version" in data ? data.version : undefined;
  if (version !== SAVED_INPUT_VERSION) throw new SavedInputUnreadable(version);
  const fields = record(data, ["version", "identity", "id", "intent"]);
  if (fields.identity !== identity || typeof fields.id !== "string" || !/^[0-9a-f]{64}$/.test(fields.id)) throw unreadable();
  const intent = intentJson(intentFromJson(fields.intent));
  const result: SavedInput = Object.freeze({ version: 3, identity, id: fields.id, intent });
  // Reject noncanonical encodings; the raw storage is preserved by callers.
  if (JSON.stringify(result) !== value) throw unreadable();
  return result;
}
async function read(identity: string): Promise<SavedInput | undefined> {
  const value = await AsyncStorage.getItem(prefix + identity);
  return value === null ? undefined : decodeSavedInput(identity, value);
}
export class PendingInputConflict extends Error {
  constructor(readonly pending: SavedInput) { super("Finish the saved group action before starting another action."); }
}
export function loadInput(identity: core.IdentityReference): Promise<SavedInput | undefined> {
  const key = identityKey(identity);
  return serialized(key, () => read(key));
}
async function save(input: SavedInput, ticket: number): Promise<void> {
  await serialized(input.identity, async () => {
    const current = await read(input.identity);
    if (current !== undefined && !sameInput(current, input)) throw new PendingInputConflict(current);
    await AsyncStorage.setItem(prefix + input.identity, JSON.stringify(input));
  }, ticket);
}
function removeMatching(input: SavedInput, ticket = presentationEpoch()): Promise<void> {
  return serialized(input.identity, async () => {
    const current = await read(input.identity);
    if (current !== undefined && sameInput(current, input)) await AsyncStorage.removeItem(prefix + input.identity);
  }, ticket);
}
export class InputRejected extends Error {
  constructor(readonly input: SavedInput, cause: unknown) { super("Update this action before trying again. Its input was rejected before it could be applied.", { cause }); }
}
export class InputExpired extends Error {
  constructor(readonly input: SavedInput, cause: unknown) {
    super("This saved action has expired. Its earlier result may be unknown.", { cause });
  }
}
/** The person's explicit release of a saved action that has no saved result.
 * Absence of a result does not establish that nothing happened; this neither
 * cancels nor retires native work. */
export async function releaseInput(client: groups.ClientLike, identity: core.IdentityReference, input: SavedInput): Promise<void> {
  const ticket = presentationEpoch();
  requirePresentationEpoch(ticket);
  if (input.identity !== identityKey(identity) || hex(await client.identity()) !== hex(identity.publicHash)) {
    throw new Error("This action belongs to a different identity. The saved action has been kept.");
  }
  if (await client.operation(inputId(input)) !== undefined) {
    throw new Error("A saved result is available. Check this action before continuing.");
  }
  await serialized(input.identity, async () => {
    const current = await read(input.identity);
    if (current === undefined) return;
    if (!sameInput(current, input)) throw new PendingInputConflict(current);
    await AsyncStorage.removeItem(prefix + input.identity);
  }, ticket);
}
export function releaseExpiredInput(client: groups.ClientLike, identity: core.IdentityReference, expired: InputExpired): Promise<void> {
  return releaseInput(client, identity, expired.input);
}
/** Remove a saved action this build cannot read, on the person's request. A
 * readable action is kept: it has its own result check. */
export function discardUnreadableInput(identity: core.IdentityReference): Promise<void> {
  const key = identityKey(identity);
  return serialized(key, async () => {
    const value = await AsyncStorage.getItem(prefix + key);
    if (value === null) return;
    try { decodeSavedInput(key, value); } catch (cause) {
      if (cause instanceof SavedInputUnreadable) { await AsyncStorage.removeItem(prefix + key); return; }
      throw cause;
    }
    throw new Error("The saved action can be read again. Check its result instead.");
  });
}
export function acknowledgeInput(input: SavedInput, operation: groups.GroupOperation, ticket = presentationEpoch()): Promise<void> {
  if (hex(operation.request.id) !== input.id || encodeIntent(operation.request.intent) !== JSON.stringify(input.intent)) {
    return Promise.reject(new Error("Native action evidence does not match the saved input. The input has been kept."));
  }
  return removeMatching(input, ticket);
}
export async function submitInput(client: groups.ClientLike, identity: core.IdentityReference, input: SavedInput,
  context: groups.GroupExecutionContext): Promise<groups.GroupOperation> {
  const ticket = presentationEpoch();
  requirePresentationEpoch(ticket);
  if (input.identity !== identityKey(identity) || hex(await client.identity()) !== hex(identity.publicHash)) {
    throw new Error("This group client belongs to a different identity. No action was submitted.");
  }
  await save(input, ticket);
  requirePresentationEpoch(ticket); // Never hold the storage section across a native wait.
  let result: groups.GroupOperation;
  try { result = await client.submit(inputId(input), inputIntent(input), context); }
  catch (cause) {
    if (cause !== null && typeof cause === "object" && protocolValues.GroupApiError.Retry.instanceOf(cause) &&
        cause.inner.reason === protocolValues.GroupRetryError.Expired) {
      throw new InputExpired(input, cause);
    }
    if (cause !== null && typeof cause === "object" && protocolValues.GroupApiError.InvalidInput.instanceOf(cause)) {
      await removeMatching(input, ticket); // If cleanup is uncertain, keep the form locked.
      throw new InputRejected(input, cause);
    }
    throw cause;
  }
  await acknowledgeInput(input, result, ticket);
  return result;
}
export { deviceClock } from "./clock";
