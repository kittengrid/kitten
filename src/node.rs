use anyhow::{Result, ensure};
use std::{collections::HashMap, sync::RwLock, thread};
use sysinfo::System;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Resources {
    pub cpu: usize,
    /// Memory in MiB.
    pub memory: u64,
}

impl Resources {
    pub fn detect() -> Result<Self> {
        let mut system = System::new()?;
        system.refresh_memory();
        let mut bytes = system.total_memory();
        if let Some(limits) = system.cgroup_limits() {
            bytes = bytes.min(limits.total_memory);
        }
        Ok(Self {
            cpu: thread::available_parallelism()?.get(),
            memory: bytes / (1024 * 1024),
        })
    }

    pub fn usable(self) -> bool {
        self.cpu > 0 && self.memory > 0
    }
}

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum ReserveError {
    #[error("A reservation requires positive CPU and memory")]
    Empty,
    #[error("Sandbox already has a reservation")]
    Duplicate,
    #[error("Insufficient allocatable resources")]
    Insufficient,
}

pub struct Node {
    total: Resources,
    allocatable: Resources,
    allocations: RwLock<HashMap<Uuid, Resources>>,
}

impl Node {
    pub fn new(total: Resources, cpu: Option<usize>, memory: Option<u64>) -> Result<Self> {
        let cpu = cpu.unwrap_or(total.cpu);
        let memory = memory.unwrap_or(total.memory);
        ensure!(
            (1..=total.cpu).contains(&cpu),
            "CPU must be between 1 and {} logical cores",
            total.cpu
        );
        ensure!(
            (1..=total.memory).contains(&memory),
            "Memory must be between 1 and {} MiB",
            total.memory
        );
        Ok(Self {
            total,
            allocatable: Resources { cpu, memory },
            allocations: RwLock::default(),
        })
    }

    pub fn total(&self) -> Resources {
        self.total
    }

    pub fn allocatable(&self) -> Resources {
        self.allocatable
    }

    // Capacity is derived from reservations, never from a second mutable counter.
    fn remaining(&self, allocations: &HashMap<Uuid, Resources>) -> Resources {
        allocations
            .values()
            .fold(self.allocatable, |free, used| Resources {
                cpu: free.cpu - used.cpu,
                memory: free.memory - used.memory,
            })
    }

    pub fn available(&self) -> Resources {
        self.remaining(&self.allocations.read().unwrap())
    }

    pub fn reserve(&self, id: Uuid, request: Resources) -> Result<(), ReserveError> {
        if !request.usable() {
            return Err(ReserveError::Empty);
        }
        // Check and insert under the same lock so concurrent requests cannot overcommit.
        let mut allocations = self.allocations.write().unwrap();
        if allocations.contains_key(&id) {
            return Err(ReserveError::Duplicate);
        }
        let free = self.remaining(&allocations);
        if request.cpu > free.cpu || request.memory > free.memory {
            return Err(ReserveError::Insufficient);
        }
        allocations.insert(id, request);
        Ok(())
    }

    pub fn release(&self, id: Uuid) -> Option<Resources> {
        self.allocations.write().unwrap().remove(&id)
    }
}
