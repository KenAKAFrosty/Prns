// Identity conversions: the wrapper's ownership logic is under test, not the generated adapter.
export const liftLifecycleSnapshot = value => value;
export const lowerResourceCompression = value => value;
export const liftCommandSettlement = value => ({ lifted: value });
export const liftDiagnosticEvent = value => ({ lifted: value });
export function liftApplicationEvent(value, resources) {
  return value.tag === 'ResourceAvailable'
    ? { tag: 'ResourceAvailable', data: { linkId: value.linkId, resource: resources(value.resource) } }
    : value;
}
