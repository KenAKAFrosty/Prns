import type { prns_identities_core as core } from "@prns/app-bindings";
import { hex } from "./bytes";

export function identityKey(reference: core.IdentityReference): string {
  return `${hex(reference.id.incarnation)}:${reference.id.sequence}:${hex(reference.publicHash)}`;
}

/** The identity service ID of PRNS group messaging, as `groupService()` in the
 * service runtime reports it. Group operations need an identity to carry it. */
export const GROUP_SERVICE_ID: core.IdentityServiceId = 0x67727073;
export function hasGroupService(record: { services: readonly core.IdentityServiceId[] } | undefined): boolean {
  return record?.services.includes(GROUP_SERVICE_ID) === true;
}
