# prns-storage

`prns-storage` runs blocking storage work, such as file writes with `fsync` or
database transactions, on one dedicated thread with a bounded queue. It also
provides helpers for files and directories that only the current user may read,
and, with the `redb` feature, one private redb database. It has no async runtime
and no dependencies outside `std`, apart from `rustix` on Unix for the file
checks and `redb` when that feature is on.

## Example

The initializer runs on the worker thread and opens the resources there, so
they never cross threads. Each job carries its own reply channel.
[`examples/counter.rs`](examples/counter.rs) is the complete program.

```rust
let capacity = NonZeroUsize::new(16).ok_or("capacity must be non-zero")?;
let mut worker = Worker::start("counter", capacity, |inbox: Inbox<Job>| {
    let mut count = 0;
    inbox.run(|job| match job {
        Job::Increment { reply } => {
            count += 1;
            let _ = reply.send(count);
        }
    });
    Ok::<(), std::io::Error>(())
})?;
let (reply, replies) = mpsc::channel();
worker.client().try_submit(Job::Increment { reply })?;
println!("count = {}", replies.recv()?);
worker.close()?;
```

## Submitting jobs

`Worker::client()` returns a `Client`. `try_submit` never blocks: it returns the
job inside `SubmitError` when the queue is full, when the worker is closed, or
when called from the worker's own thread, where waiting for the job would
deadlock. At most `capacity` jobs wait in the queue while one job runs.

A job that was accepted always runs, even if the submitter drops the reply
receiver, so a write is never skipped because nobody waits for its result.
Jobs run one at a time in submission order, and a running job cannot be
interrupted, so each job should do a bounded amount of work.

`Worker::control_client()` submits to a single control slot that is separate
from the ordinary queue, for code that manages the worker's lifecycle. A
control job runs ahead of queued ordinary jobs. After each control job, one
ordinary job runs before the next control job, so a stream of control jobs
cannot starve ordinary work. A second waiting control job is rejected as `Full`.

## Scopes

Several users can share one worker. `Worker::scope()` returns a `ScopeOwner`
whose clients submit to the same queue. `ScopeOwner::close` stops that scope's
clients and waits until the scope's accepted jobs have run, while other scopes
keep working. Dropping a `ScopeOwner` stops its clients without waiting.

## Closing

- `Worker::request_close` stops accepting jobs, even when the queue is full,
  and returns at once. Dropping the `Worker` does the same.
- `Worker::close` also waits for every accepted job, drops the initializer's
  resources, joins the thread, and returns how the worker finished. Repeated
  calls return the same result.
- `Worker::closed` returns a `Completion` future that resolves with that result.
  It needs no async runtime and does not close the worker by itself.
- `close_signal` returns a `CloseSignal` that reports, without blocking, whether
  the worker has stopped accepting jobs.

If a job panics, the worker stops, drops the jobs still queued, and `close`
returns `CloseError::Panicked`. Scopes with dropped jobs report
`DrainError::WorkerFailed`. A panic says nothing about whether the interrupted
job's writes reached storage.

`Worker::start`, `Worker::close` and `ScopeOwner::close` have no timeout: they
wait as long as the initializer or the accepted jobs take. To wait for shutdown
with a deadline, call `request_close` and wait on `Worker::closed` with your
own timer.

## Handlers with their own futures

`Inbox::run_owned` is for a handler that keeps futures between jobs, for
example network sends started by earlier jobs. The handler receives
`OwnerEvent::Job`, `OwnerEvent::Progress` when one of its futures is woken, and
`OwnerEvent::Closing` once. It returns `OwnerProgress::Pending` until its own
work is finished; the worker exits only after closing, with an empty queue and a
handler that returned `OwnerProgress::Drained`. Progress events and queued jobs
alternate, so a future that wakes itself continuously cannot starve the queue.

## Private files

The `files` module creates and opens private files and directories:
`create_private_directory` (mode `0700`), `create_private_file` (mode `0600`,
never replacing an existing path), `open_private_file` and
`check_private_directory`. Each opens the path once without following a symlink
in its last component, then checks the open handle: file type, owner (the
current effective user), no group or other access, and a single link for files.
Nothing is ever repaired or deleted. `sync_directory` syncs any directory so
that entries created or renamed in it are durable.

These checks do not cover ancestor directories: a process that can rename an
ancestor can still redirect a path. Only Unix is supported; on other platforms
every function returns `files::Error::UnsupportedPlatform`.

## Database (`redb` feature)

The `database` module opens one redb database in a private file. Open it inside
the worker's initializer, so the database stays on the worker thread:

- `Owner::create_new(path, options, initialize)` creates a new private file
  (mode `0600`, never replacing an existing path) and runs `initialize` in the
  first write transaction, committed with immediate durability. If `initialize`
  fails, nothing it wrote is committed and the file stays.
- `Owner::open_existing(path, options, validate)` opens an existing file and runs
  `validate` in one read transaction. It never creates a missing file or table.

The parent directory must be private, as for the `files` helpers. Both calls sync
the file and its directory before returning, so an error can follow a durable
commit. Nothing here deletes, repairs or migrates a database. `Options` sets
redb's page cache, from 1 MiB to 1 GiB; it does not bound the file size.
