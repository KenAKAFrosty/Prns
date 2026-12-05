# Identity runtime controller

`prns-identities-runtime` keeps the running side of each local identity in step
with its catalog record in `prns-identities-core`. It reserves resources before
an identity's services start, decides whether new work may begin, and lets a
pause or retirement finish only after every service reports that it has stopped.
It also schedules announces for every identity on one host. The crate is
`no_std`, allocation-free and forbids unsafe code. It owns no executor, clock,
key material, interface or Reticulum node; the caller supplies the tables, the
clock readings and a `ScopedDriver` that does the actual work.

## Tables and budget

Create one `RuntimeState<IDENTITIES, SERVICES, LEASES>` for the life of the
process and borrow it with `Controller::new` for each call. `IDENTITIES` bounds
running identities, `SERVICES` the services of one identity, and `LEASES` the
work in flight across all identities. One extra slot is kept so a failed
activation can always be cleaned up. Nothing grows at runtime.

`Budget` sets the host's total `Resources` (held keys, destinations, request
handlers, Links, queue slots) and an `infrastructure_reserve` that no identity
may use. An identity's whole `ActivationPlan` is reserved at once and stays
reserved until its cleanup is confirmed, including after a partial activation.

## Authority and scopes

Every call takes an `Authority` that checks the current durable session and
lifecycle action; `IdentityStore::runtime_authority` in `prns-identities` is
the file-backed one. Hold one exclusive lock across each controller call and
the work it authorizes. Driver calls receive a `Scope` (owner, identity,
session, revision, generation, service, step); queued work must call
`Controller::validate_scope` when it runs. `Progress::Pending` and driver errors
keep all state; retry with the same scope.

## Starting an identity

1. Pass the core's `Action::Activate` and its plan to `begin_activation`.
2. Drive `fence_previous_workers`, `preflight`, then `prepare_service` and
   `activate_service` for every service. Preparation restores the existing key
   and service state; it never creates a missing key.
3. `finish_activation` returns an `ActivationReceipt`. Acknowledge its ticket
   with the core's `ack_activated`, then call `confirm_activation`.

## Admitting work

Admission is the check that an identity's lifecycle state allows a new piece of
work. The core issues an `AdmissionGuard`; `admit_mutation` turns a
`ServiceMutation` or `Network` guard into a `MutationLease`, which tracks one
request so a pause waits for it. Settle it with `complete_mutation` and a
`Settlement`; dropping a lease does not settle it. `network_permit` is available
only after activation is confirmed, and must be checked again at dispatch.

## Stopping an identity

1. After the core's `apply_stop`, pass its `Action::Quiesce` to
   `begin_quiescence`. New work is refused; admitted work may finish.
2. Settle every lease, then `quiesce_service` for each service. Its
   `QuiescenceEvidence` must show no Links, queued egress, announces,
   destinations or handlers, and durable receive state.
3. `finish_quiescence` asks the driver to release the identity and returns a
   `QuiescenceReceipt` with a fresh `DependencyReport`. Acknowledge it with the
   core's `ack_quiesced` (or `ack_recovery_quiesced`), then `confirm_quiescence`.

AddService and RemoveService stop the identity the same way and acknowledge with
`ack_configuration_quiesced`. Only `Action::InitializeService` may call
`configuration::initialize_service`, which runs a synchronous
`ServiceInitializer`; the identity stays paused afterwards.

After an uncertain catalog write, reload the core and keep the runtime table.
`reconcile_activation` and `recover_quiescence` resume the same operation.

To shut down the process, `Controller::begin_termination` returns a
`TerminationToken` and refuses new activation and work. Drive every owner in
`RuntimeState::owner_tokens` through the stop steps under that token, then
`confirm_termination`; `termination_complete` is true once nothing is held.
Termination changes no catalog state, so enabled identities start again on the
next launch.

## Announce scheduling

`announce::Scheduler` borrows a `Storage`, two `Snapshot<ENTRIES>` buffers and a
`Runtime<ENTRIES>`, keyed by `AnnounceKey` (identity and service). `Interval` is
`Manual` or `Every(Millis)` within `COOLDOWN..=MAX_INTERVAL`, plus up to 25%
`Jitter`. Times are `MonotonicMillis` and an optional `WallMillis`.

`reserve_next` takes the time, an `InterfaceAvailability` and a jitter sample,
and returns at most one batch per `COOLDOWN` (60 seconds) for the whole host.
The reservation is stored before it is returned, and `complete` records which
channels the host accepted. `request_manual` returns a `ManualRequest`;
`Queued` and `Throttled` both mean "not yet sent". Manual requests are not
stored, `reload` starts a fresh cooldown, and unfinished attempts are never
replayed. Answers to path requests are not scheduled here.

## Limits

`Capabilities` are the driver's own claims; the controller cannot check them,
nor enforce quotas inside a service or the Reticulum engine. Host acceptance of
an announce is not proof of transmission. Protection against rolling storage
back to an older valid state is the storage adapter's job.
