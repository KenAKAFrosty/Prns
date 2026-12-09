use prns_identities_core::{Catalog, Storage};

/// Failures belong to the durable adapter, independently of the coordinator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    BeforeWrite,
    AfterWrite,
    StaleRevision,
    Read,
}

#[derive(Clone)]
pub struct Durable<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize> {
    pub catalog: Catalog<IDENTITIES, OPERATIONS, SERVICES>,
    pub revision: u64,
    pub writes: usize,
    pub fail_write: Option<(usize, Failure)>,
    pub fail_read: bool,
}

impl<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>
    Durable<IDENTITIES, OPERATIONS, SERVICES>
{
    pub fn new(catalog: Catalog<IDENTITIES, OPERATIONS, SERVICES>) -> Self {
        let revision = catalog.revision();
        Self {
            catalog,
            revision,
            writes: 0,
            fail_write: None,
            fail_read: false,
        }
    }

    pub fn fail_next(&mut self, failure: Failure) {
        self.fail_write = Some((self.writes + 1, failure));
    }

    /// A reboot retains only durable bytes, never an injected transient failure.
    pub fn reboot(&mut self) {
        self.fail_write = None;
        self.fail_read = false;
    }
}

impl<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>
    Storage<IDENTITIES, OPERATIONS, SERVICES> for Durable<IDENTITIES, OPERATIONS, SERVICES>
{
    type Error = Failure;

    fn load(
        &mut self,
        into: &mut Catalog<IDENTITIES, OPERATIONS, SERVICES>,
    ) -> Result<(), Self::Error> {
        if self.fail_read {
            return Err(Failure::Read);
        }
        into.copy_from(&self.catalog);
        Ok(())
    }

    fn compare_and_store(
        &mut self,
        expected_revision: u64,
        next: &Catalog<IDENTITIES, OPERATIONS, SERVICES>,
    ) -> Result<(), Self::Error> {
        self.writes += 1;
        let failure = self
            .fail_write
            .filter(|(write, _)| *write == self.writes)
            .map(|(_, failure)| failure);
        if failure == Some(Failure::BeforeWrite) {
            return Err(Failure::BeforeWrite);
        }
        if expected_revision != self.revision {
            return Err(Failure::StaleRevision);
        }
        self.catalog.copy_from(next);
        self.revision = next.revision();
        if failure == Some(Failure::AfterWrite) {
            return Err(Failure::AfterWrite);
        }
        Ok(())
    }
}
