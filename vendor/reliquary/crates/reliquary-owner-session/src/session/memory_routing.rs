use super::*;
use reliquary_memory_core::MemoryRoutingMetadata;

impl RelWriter {
    pub fn publish_memory_routing(
        &mut self,
        route: MemoryRoutingMetadata,
    ) -> Result<bool, OwnerSessionError> {
        self.ensure_write_ready()?;
        self.publish_memory_routing_after_fence(route)
    }

    pub fn publish_native_import_memory_routing(
        &mut self,
        import_id: &str,
        route: MemoryRoutingMetadata,
    ) -> Result<bool, OwnerSessionError> {
        self.validate_native_import_memory(import_id, route.memory_id)?;
        self.publish_memory_routing_after_fence(route)
    }

    fn publish_memory_routing_after_fence(
        &mut self,
        route: MemoryRoutingMetadata,
    ) -> Result<bool, OwnerSessionError> {
        if self.session.memory_source_removed(route.memory_id) {
            return Err(OwnerSessionError::ManagementStale);
        }
        let before = self.container.writer_lease_proof();
        if before.is_none() || before != self.session.writer_lease_proof {
            return Err(OwnerSessionError::ManagementStale);
        }
        let result = self
            .session
            .common
            .memories
            .publish_routing_metadata(&mut self.container, route);
        let after = self.container.writer_lease_proof();
        if result.is_ok() {
            self.session.writer_lease_proof = after;
        } else if before != after || matches!(&result, Err(MemoryError::Container(_))) {
            self.session.write_poisoned = true;
        }
        Ok(result?)
    }
}

impl PhyWriter {
    pub fn publish_memory_routing(
        &mut self,
        route: MemoryRoutingMetadata,
    ) -> Result<bool, OwnerSessionError> {
        let before = self.container.writer_lease_proof();
        if self.poisoned || before.is_none() || before != self.writer_lease_proof {
            return Err(OwnerSessionError::ManagementStale);
        }
        let result = self
            .common
            .memories
            .publish_routing_metadata(&mut self.container, route);
        let after = self.container.writer_lease_proof();
        if result.is_ok() {
            self.writer_lease_proof = after;
        } else if before != after || matches!(&result, Err(MemoryError::Container(_))) {
            self.poisoned = true;
        }
        Ok(result?)
    }
}
