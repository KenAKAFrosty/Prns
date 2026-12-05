//! Requests other members send to this node: enrollment and sync.
use super::*;

pub(super) async fn inbound_enrollment(
    client: &Client,
    network: &enrollment::Network,
    mut jobs: mpsc::Receiver<RequestJob>,
) -> Result<(), Error> {
    while let Some(job) = jobs.recv().await {
        diagnostics::emit(
            Event::EnrollmentReceived,
            "accepted_by_ingress",
            job.data().len(),
        );
        let response = tokio::time::timeout(STORE_WAIT, async {
            client
                .enrollment_handle(job.requester(), job.data().to_vec(), now_seconds()?)
                .await
        })
        .await;
        match response {
            Ok(Ok(response)) => {
                diagnostics::emit(Event::EnrollmentHandled, "committed", job.data().len());
                // A committed frame can queue outbound enrollment work, such as
                // the welcome for an accepted invitation, that only a sweep lists.
                client.wake();
                let category = match network.respond(&job, &response).await {
                    Ok(()) => "queued",
                    Err(ref error) => diagnostics::network_category(error),
                };
                diagnostics::emit(Event::EnrollmentResponse, category, response.len());
            }
            Ok(Err(error)) => diagnostics::emit(
                Event::EnrollmentHandled,
                diagnostics::error_category(&error),
                job.data().len(),
            ),
            Err(_) => {
                diagnostics::emit(Event::EnrollmentHandled, "store_timeout", job.data().len())
            }
        }
    }
    Ok(())
}

pub(super) async fn inbound_sync(
    lanes: &Lanes,
    mut jobs: mpsc::Receiver<RequestJob>,
    recoveries: &crate::schedule::Recoveries,
    stored: &Notify,
) -> Result<(), Error> {
    let (client, host) = (&lanes.client, &lanes.host);
    let (destination, limits, policy) = (lanes.sync_destination, lanes.limits, lanes.policy);
    while let Some(job) = jobs.recv().await {
        diagnostics::emit(Event::SyncReceived, "accepted_by_ingress", job.data().len());
        let Ok(group) = request_group(job.data()) else {
            diagnostics::emit(
                Event::SyncServed,
                "malformed_group_request",
                job.data().len(),
            );
            continue;
        };
        let mut trace =
            diagnostics::AttemptTrace::start("inbound", &group.0, job.requester().as_bytes());
        let result = async {
            let config = client.for_group(group).network_config().await?;
            if config.group != group {
                return Err(Error::Configuration);
            }
            let network = network(host, destination, limits, policy, &config).await?;
            let mut store = storage(client, config);
            let options = SyncOptions {
                incarnation: store.config.incarnation,
                clock: SystemClock.now(),
                budget: BUDGET,
            };
            let served = serve_storage_with_options(&network, &mut store, &job, options).await;
            // A Submit can store its envelopes even when the response is lost.
            if request_effect(job.data()) == Ok(RequestEffect::Writes) {
                stored.notify_one();
            }
            served.map_err(Error::from)?;
            if let Some(hint) =
                crate::schedule::authenticated_recovery(&network, &store, &job).await
            {
                recoveries.offer(hint);
            }
            Ok(())
        }
        .await;
        trace.finish(match &result {
            Ok(()) => "served",
            Err(error) => diagnostics::error_category(error),
        });
        if let Err(error) = result {
            diagnostics::emit(
                Event::SyncServed,
                diagnostics::error_category(&error),
                job.data().len(),
            );
        }
    }
    Ok(())
}
