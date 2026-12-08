use crate::{
    DreamCandidateContexts, DreamEvaluationError, DreamPairClassification, DreamPairEvaluator,
    DreamPairVerification, DreamVerificationPolicy, GeneralEndpoint,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
type PairEvaluation =
    Result<(DreamPairClassification, Option<DreamPairVerification>), DreamEvaluationError>;
impl<C: GeneralEndpoint, V: GeneralEndpoint> DreamPairEvaluator<C, V> {
    pub fn evaluate_frontier<S: DreamCandidateContexts + Sync>(
        &self,
        staged: &[&S],
        verification_policy: DreamVerificationPolicy,
        inference_concurrency: usize,
    ) -> Result<Vec<Vec<PairEvaluation>>, DreamEvaluationError>
    where
        S::Context: Sync,
    {
        let staged_candidates: Vec<Vec<&S::Context>> = staged
            .iter()
            .map(|candidates| candidates.candidates())
            .collect();
        let mut work = Vec::new();
        let max_candidates = staged_candidates.iter().map(Vec::len).max().unwrap_or(0);
        for candidate_index in 0..max_candidates {
            for (memory_index, candidates) in staged_candidates.iter().enumerate() {
                if let Some(&candidate) = candidates.get(candidate_index) {
                    work.push((
                        memory_index,
                        candidate_index,
                        staged[memory_index].source(),
                        candidate,
                    ));
                }
            }
        }

        let mut evaluated: Vec<Vec<Option<PairEvaluation>>> = staged_candidates
            .iter()
            .map(|candidates| {
                std::iter::repeat_with(|| None)
                    .take(candidates.len())
                    .collect()
            })
            .collect();

        let worker_count = inference_concurrency.max(1).min(work.len());
        if worker_count > 0 {
            let next = AtomicUsize::new(0);
            let stop = AtomicBool::new(false);
            let results = thread::scope(|scope| {
                let handles: Vec<_> = (0..worker_count)
                    .map(|_| {
                        scope.spawn(|| {
                            let mut local = Vec::new();
                            loop {
                                if stop.load(Ordering::Acquire) {
                                    break;
                                }
                                let work_index = next.fetch_add(1, Ordering::Relaxed);
                                let Some(&(memory_index, candidate_index, source, candidate)) =
                                    work.get(work_index)
                                else {
                                    break;
                                };
                                let result = self.evaluate_pair_with_retries(
                                    verification_policy,
                                    source,
                                    candidate,
                                );
                                let backpressure = result
                                    .as_ref()
                                    .is_err_and(DreamEvaluationError::is_backpressure);
                                local.push((memory_index, candidate_index, result));
                                if backpressure {
                                    stop.store(true, Ordering::Release);
                                    break;
                                }
                            }
                            local
                        })
                    })
                    .collect();
                // Join every scoped worker before resuming any panic payload.
                let mut collected = Vec::new();
                let mut first_panic = None;
                for handle in handles {
                    match handle.join() {
                        Ok(results) => collected.extend(results),
                        Err(payload) => {
                            if first_panic.is_none() {
                                first_panic = Some(payload);
                            }
                        }
                    }
                }
                if let Some(payload) = first_panic {
                    std::panic::resume_unwind(payload);
                }
                collected
            });
            for (memory_index, candidate_index, result) in results {
                match result {
                    Err(error) if error.is_backpressure() => return Err(error),
                    result => evaluated[memory_index][candidate_index] = Some(result),
                }
            }
        }

        Ok(evaluated
            .into_iter()
            .map(|memory| {
                memory
                    .into_iter()
                    .map(|result| result.expect("Dream frontier pair was not evaluated"))
                    .collect()
            })
            .collect())
    }
}
