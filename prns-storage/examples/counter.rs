//! A worker that keeps a counter on its own thread and answers each job.

use prns_storage::{Inbox, Worker};
use std::{error::Error, num::NonZeroUsize, sync::mpsc};

enum Job {
    Increment { reply: mpsc::Sender<u64> },
}

fn main() -> Result<(), Box<dyn Error>> {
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
    Ok(())
}
