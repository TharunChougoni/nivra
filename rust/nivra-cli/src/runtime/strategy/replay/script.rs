//! A candidate's strategy, run in the replay's own process.
use crate::runtime::strategy::Failure;
use nivra_sandbox::luau::action::{ActionBudget, ActionObservation, ActionOutput, ActionVm};

pub(super) struct Script {
    source: String,
    params_json: String,
    budget: ActionBudget,
    /// Absent before the first call and after a failed one.
    vm: Option<ActionVm>,
}

impl Script {
    pub(super) fn new(source: String, params_json: String, budget: ActionBudget) -> Self {
        Self {
            source,
            params_json,
            budget,
            vm: None,
        }
    }

    /// Run one call. A failure drops the script's state, as it ends a paper
    /// worker's process, and the next call loads the script again.
    pub(super) fn call(
        &mut self,
        observation: &ActionObservation<'_>,
    ) -> Result<Vec<ActionOutput>, Failure> {
        let mut vm = match self.vm.take() {
            Some(vm) => vm,
            None => ActionVm::load(&self.source, &self.params_json, self.budget)?,
        };
        let actions = vm.on_observation(observation)?;
        self.vm = Some(vm);
        Ok(actions)
    }
}
