use std::collections::{BTreeSet, HashMap, HashSet};

use crate::gitlab_wrap::Job;

/// Pending jobs that are not dispatched again
#[derive(Debug, Default)]
pub struct HandledJobs {
    /// Launched jobs and the runner instance launched for each of them
    launched: HashMap<u64, String>,
    /// Jobs without a matching runner instance
    unmatched: HashSet<u64>,
}

/// Changes to the handled jobs from a single poll
#[derive(Debug, Default)]
pub struct PollOutcome {
    /// Launched jobs that were dispatched again because they were stranded
    pub released: Vec<u64>,
    /// Jobs launched in this poll and the runner instance launched for each of them
    pub launched: Vec<(u64, String)>,
    /// Jobs without a matching runner instance
    pub unmatched: Vec<u64>,
}

impl HandledJobs {
    pub fn contains(&self, job_id: u64) -> bool {
        self.launched.contains_key(&job_id) || self.unmatched.contains(&job_id)
    }

    /// Runner instances that were launched for any of the pending jobs
    pub fn launched_runners(&self, pending: &[Job]) -> BTreeSet<&String> {
        pending
            .iter()
            .filter_map(|job| self.launched.get(&job.id))
            .collect()
    }

    /// Launched jobs that are still pending although their runner instance has no active launch left.
    /// A launch is not bound to the job it was made for: its runner may have taken another job or none at all,
    /// so nothing will pick these jobs up unless they are dispatched again.
    /// Runner instances missing from `active` could not be counted, their jobs are left alone.
    pub fn stranded(&self, pending: &[Job], active: &HashMap<String, usize>) -> Vec<u64> {
        pending
            .iter()
            .filter(|job| {
                self.launched
                    .get(&job.id)
                    .and_then(|runner| active.get(runner))
                    .is_some_and(|count| *count == 0)
            })
            .map(|job| job.id)
            .collect()
    }

    pub fn apply(&mut self, outcome: PollOutcome) {
        for job_id in outcome.released {
            self.launched.remove(&job_id);
        }
        self.launched.extend(outcome.launched);
        self.unmatched.extend(outcome.unmatched);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: u64) -> Job {
        Job {
            id,
            name: format!("job-{}", id),
            tags: vec!["cpu".into()],
        }
    }

    fn active(list: &[(&str, usize)]) -> HashMap<String, usize> {
        list.iter()
            .map(|(name, n)| (name.to_string(), *n))
            .collect()
    }

    fn handled(launched: &[(u64, &str)], unmatched: &[u64]) -> HandledJobs {
        let mut handled = HandledJobs::default();
        handled.apply(PollOutcome {
            released: vec![],
            launched: launched
                .iter()
                .map(|(id, runner)| (*id, runner.to_string()))
                .collect(),
            unmatched: unmatched.to_vec(),
        });
        handled
    }

    #[test]
    fn launched_and_unmatched_jobs_are_handled() {
        let handled = handled(&[(1, "cpu")], &[2]);
        assert!(handled.contains(1));
        assert!(handled.contains(2));
        // deferred jobs are neither launched nor unmatched, so they are dispatched again
        assert!(!handled.contains(3));
    }

    #[test]
    fn launched_runners_of_pending_jobs() {
        let handled = handled(&[(1, "cpu"), (2, "nvidia_l40s"), (3, "amd_mi210")], &[4]);
        let runners: Vec<_> = handled
            .launched_runners(&[job(1), job(2), job(4), job(5)])
            .into_iter()
            .cloned()
            .collect();
        assert_eq!(runners, vec!["cpu", "nvidia_l40s"]);
    }

    #[test]
    fn job_stranded_once_its_runner_has_no_active_launch() {
        let handled = handled(&[(1, "cpu")], &[]);
        assert_eq!(handled.stranded(&[job(1)], &active(&[("cpu", 0)])), vec![1]);
    }

    #[test]
    fn job_not_stranded_while_its_runner_has_active_launches() {
        // the launch may still be queued in Slurm or about to request a job
        let handled = handled(&[(1, "cpu")], &[]);
        assert!(handled
            .stranded(&[job(1)], &active(&[("cpu", 1)]))
            .is_empty());
    }

    #[test]
    fn job_not_stranded_if_its_runner_was_not_counted() {
        let handled = handled(&[(1, "cpu")], &[]);
        assert!(handled.stranded(&[job(1)], &active(&[])).is_empty());
    }

    #[test]
    fn only_pending_launched_jobs_are_stranded() {
        // job 1 is no longer pending, job 3 was never launched, job 4 had no matching runner
        let handled = handled(&[(1, "cpu"), (2, "cpu")], &[4]);
        let pending = [job(2), job(3), job(4)];
        assert_eq!(handled.stranded(&pending, &active(&[("cpu", 0)])), vec![2]);
    }

    #[test]
    fn stranded_jobs_follow_their_own_runner() {
        let handled = handled(&[(1, "cpu"), (2, "nvidia_l40s")], &[]);
        let pending = [job(1), job(2)];
        let counts = active(&[("cpu", 2), ("nvidia_l40s", 0)]);
        assert_eq!(handled.stranded(&pending, &counts), vec![2]);
    }

    #[test]
    fn released_job_is_dispatched_again_and_recorded_with_its_new_runner() {
        let mut handled = handled(&[(1, "nvidia_l40s")], &[]);
        handled.apply(PollOutcome {
            released: vec![1],
            ..Default::default()
        });
        assert!(!handled.contains(1));
        handled.apply(PollOutcome {
            launched: vec![(1, "nvidia_rocinante".into())],
            ..Default::default()
        });
        let runners: Vec<_> = handled
            .launched_runners(&[job(1)])
            .into_iter()
            .cloned()
            .collect();
        assert_eq!(runners, vec!["nvidia_rocinante"]);
    }

    #[test]
    fn released_and_relaunched_in_the_same_poll() {
        let mut handled = handled(&[(1, "cpu")], &[]);
        handled.apply(PollOutcome {
            released: vec![1],
            launched: vec![(1, "cpu".into())],
            unmatched: vec![],
        });
        assert!(handled.contains(1));
    }
}
