use crate::{ServedTarget, StartError};
use canaveral_agent_protocol::Binding;
use canaveral_capability::{Advertisement, Error, Limits, Reply, Request, Target, VERSION};
use std::path::Path;
use uuid::Uuid;

pub struct Agent {
    target: Uuid,
    generation: u64,
    advertisement: Advertisement,
}

impl Agent {
    pub fn new(
        _root: &Path,
        _uid: u32,
        _gid: u32,
        target: Uuid,
        generation: u64,
    ) -> std::result::Result<Self, StartError> {
        if target.is_nil() || generation == 0 {
            return Err(StartError::Arguments);
        }
        Ok(Self {
            target,
            generation,
            advertisement: Advertisement {
                managed_staging: false,
                version: VERSION,
                operations: Vec::new(),
                limits: Limits::default(),
            },
        })
    }
}

impl Target for Agent {
    fn advertisement(&self) -> &Advertisement {
        &self.advertisement
    }

    fn invoke(&mut self, _request: Request) -> Reply {
        Reply::Error(Error::CapabilityUnsupported)
    }
}

impl ServedTarget for Agent {
    fn accepts(&self, binding: &Binding) -> bool {
        binding.target == self.target && binding.generation == self.generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canaveral_capability::{Empty, Operation};

    #[test]
    fn fallback_refuses_every_operation() {
        let target = Uuid::from_u128(1);
        let mut agent = Agent::new(Path::new("unused"), 0, 0, target, 1).unwrap();
        assert!(agent.accepts(&Binding {
            target,
            generation: 1,
            session: Uuid::from_u128(2)
        }));
        assert!(agent.advertisement().operations.is_empty());
        for &op in Operation::ALL.iter().chain([&Operation::Unknown]) {
            assert_eq!(
                agent.invoke(Request::new(op, None, Empty {}).unwrap()),
                Reply::Error(Error::CapabilityUnsupported),
            );
        }
    }
}
