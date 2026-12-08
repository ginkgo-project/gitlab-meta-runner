use async_std::future;
use itertools::{Either, Itertools};
use std::{
    collections::{BTreeSet, HashMap},
    fmt::Display,
    time::{Duration, Instant},
    u32,
};
use tokio_util::sync::CancellationToken;

use async_process::{Command, Stdio};
use futures::{future::join_all, select, AsyncReadExt, AsyncWriteExt, FutureExt};
use gitlab::AsyncGitlab;
use log::{debug, error, info, warn};
use tokio::{
    signal,
    task::JoinHandle,
    time::{self, MissedTickBehavior},
};

use crate::{
    assign::{assign_jobs, candidates, free_slots, Assignment},
    check_config, cli,
    config::{read_config, GitLabLaunchConfig, GitLabLaunchCountConfig, GitLabRunnersConfig},
    failure::{
        is_access_failure, retry_delay, AccessFailureTracker, PermanentError, ACCESS_FAILURE_GRACE,
    },
    gitlab_wrap::{fetch_pending_project_jobs, fetch_project, init_client, Job, Project},
    handled::{HandledJobs, PollOutcome},
    template::expand_launch_config_template,
};

use anyhow::{anyhow, Context};

struct MetaRunnerState {
    config: GitLabRunnersConfig,
    client: AsyncGitlab,
    project: Project,
    handled: HandledJobs,
}

fn read_runner_config(paths: &cli::Paths) -> anyhow::Result<GitLabRunnersConfig> {
    read_config(&paths.config_file).context(format!(
        "Failed reading configuration {:?}",
        paths.config_file
    ))
}

/// Connects to GitLab and looks up the configured project
async fn connect(config: &GitLabRunnersConfig) -> anyhow::Result<(AsyncGitlab, Project)> {
    let client = init_client(&config.hostname, &config.management_token)
        .await
        .context("Failed configuring GitLab API client")?;
    let project = fetch_project(&client, &config.project)
        .await
        .context(format!("Failed fetching project {}", config.project))?;
    Ok((client, project))
}

fn new_state(
    config: GitLabRunnersConfig,
    client: AsyncGitlab,
    project: Project,
) -> MetaRunnerState {
    MetaRunnerState {
        config,
        client,
        project,
        handled: HandledJobs::default(),
    }
}

/// The error to report once GitLab has been refusing access for longer than ACCESS_FAILURE_GRACE
fn access_refused() -> PermanentError {
    PermanentError(format!(
        "GitLab refused access for {} minutes, check the management token and its project access",
        ACCESS_FAILURE_GRACE.as_secs() / 60
    ))
}

async fn initialize(paths: &cli::Paths) -> anyhow::Result<MetaRunnerState> {
    let config = read_runner_config(paths)?;
    let (client, project) = connect(&config).await?;
    Ok(new_state(config, client, project))
}

/// Like `initialize`, but retries connecting to GitLab with increasing delays.
/// Gives up with a permanent error if GitLab keeps refusing access for ACCESS_FAILURE_GRACE.
async fn initialize_with_retry(paths: &cli::Paths) -> anyhow::Result<MetaRunnerState> {
    let config =
        read_runner_config(paths).context(PermanentError("Invalid configuration".into()))?;
    let mut access_failures = AccessFailureTracker::new(ACCESS_FAILURE_GRACE);
    let mut attempt = 0;
    loop {
        match connect(&config).await {
            Ok((client, project)) => return Ok(new_state(config, client, project)),
            Err(e) => {
                if is_access_failure(&e) && access_failures.record_failure(Instant::now()) {
                    return Err(e.context(access_refused()));
                }
                let delay = retry_delay(attempt);
                warn!(
                    "Failed connecting to GitLab, retrying in {} s: {:?}",
                    delay.as_secs(),
                    e
                );
                time::sleep(delay).await;
                attempt = attempt.saturating_add(1);
            }
        }
    }
}

/// Waits until either `shutdown` completes, then cancels the poll task and waits for it,
/// or the poll task ends on its own, which is always an error: the task's own error, a panic, or an unexpected stop.
async fn supervise<F: std::future::Future<Output = ()>>(
    mut task: JoinHandle<anyhow::Result<()>>,
    shutdown: F,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    tokio::select! {
        _ = shutdown => {
            cancel.cancel();
            task.await.context("Failed waiting for poll task to finish")?
        }
        result = &mut task => match result {
            Ok(Ok(())) => Err(anyhow!("Poll task stopped unexpectedly")),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(anyhow::Error::new(e).context("Poll task panicked")),
        },
    }
}

/// Timeout (in seconds) for count commands without an explicit timeout
const DEFAULT_COUNT_TIMEOUT: u32 = 10;

/// Number of active launches reported by a count command: one per non-blank line
fn parse_count_output(stdout: &str) -> usize {
    stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count()
}

/// Runs an (already expanded) count command and returns the number of active launches it reports
async fn count_active_launches(
    count: &GitLabLaunchCountConfig,
    workdir: Option<&str>,
) -> anyhow::Result<usize> {
    let mut command = Command::new(&count.executable);
    if let Some(workdir) = workdir {
        command.current_dir(workdir);
    }
    command.args(count.args.iter());
    command.stdin(Stdio::null());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.kill_on_drop(true);
    let timeout_sec = count.timeout.unwrap_or(DEFAULT_COUNT_TIMEOUT) as u64;
    let output = time::timeout(Duration::from_secs(timeout_sec), command.output())
        .await
        .context(format!("Count command {:?} timed out", command))?
        .context(format!("Failed running count command {:?}", command))?;
    if !output.status.success() {
        return Err(anyhow!(
            "Count command {:?} failed with exit code {}\nstderr:\n{}",
            command,
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(parse_count_output(&String::from_utf8_lossy(&output.stdout)))
}

/// Runner instances with a launch limit that could take one of the jobs
fn limited_runners<'a>(config: &'a GitLabRunnersConfig, jobs: &[Job]) -> BTreeSet<&'a String> {
    jobs.iter()
        .flat_map(|job| candidates(&config.runners, job))
        .filter(|(_, instance)| instance.max_launches.is_some())
        .map(|(name, _)| name)
        .collect()
}

/// Active launches of the given runner instances.
/// Runner instances whose active launches can't be counted are missing from the result.
async fn count_launches(
    paths: &cli::Paths,
    config: &GitLabRunnersConfig,
    names: BTreeSet<&String>,
    group_size: usize,
) -> HashMap<String, usize> {
    join_all(names.into_iter().map(|name| async move {
        let instance = &config.runners[name];
        let active = match expand_launch_config_template(paths, config, name, instance, group_size)
        {
            Ok(GitLabLaunchConfig {
                count: Some(count),
                workdir,
                ..
            }) => count_active_launches(&count, workdir.as_deref()).await,
            Ok(_) => Err(anyhow!("Missing [launch.count] configuration")),
            Err(e) => Err(e),
        };
        match active {
            Ok(active) => {
                debug!("Runner {} has {} launches active", name, active);
                Some((name.clone(), active))
            }
            Err(e) => {
                error!(
                    "Failed counting active launches of runner {}: {:?}",
                    name, e
                );
                None
            }
        }
    }))
    .await
    .into_iter()
    .flatten()
    .collect()
}

/// Free job slots of the given runner instances with a launch limit.
/// Runner instances whose active launches couldn't be counted are treated as full.
fn count_free_slots(
    config: &GitLabRunnersConfig,
    limited: &BTreeSet<&String>,
    active: &HashMap<String, usize>,
    group_size: usize,
) -> HashMap<String, usize> {
    limited
        .iter()
        .map(|name| {
            let max_launches = config.runners[*name].max_launches.unwrap_or(0);
            let free = active
                .get(*name)
                .map_or(0, |active| free_slots(max_launches, *active, group_size));
            ((*name).clone(), free)
        })
        .collect()
}

async fn launch_runner(config: &GitLabLaunchConfig) -> anyhow::Result<()> {
    let mut command: Command = Command::new(&config.executable);
    if let Some(workdir) = &config.workdir {
        command.current_dir(workdir);
    }
    command.args(config.args.iter());
    command.stdin(Stdio::piped());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    // if writing to stdin fails, we can't do much to fix it, so kill the process
    command.kill_on_drop(true);
    debug!("Spawning process {:?}", command);
    let mut child = command
        .spawn()
        .context(format!("Failed spawning process {:?}", command))?;
    debug!("Spawned process {:?}", child);
    {
        debug!(
            "Writing {} to stdin of {:?}",
            config.stdin.as_ref().unwrap_or(&String::new()),
            child
        );
        let stdin = child.stdin.as_mut().unwrap();
        let stdin_bytes: &[u8] = config.stdin.as_ref().map_or(&[], String::as_bytes);
        stdin
            .write_all(stdin_bytes)
            .await
            .context(format!("Failed writing to stdin of process {:?}", child))?;
    }
    debug!("Waiting for process {} to finish", child.id());
    let timeout_sec = config.timeout.unwrap_or(u32::MAX) as u64;
    let status = time::timeout(time::Duration::from_secs(timeout_sec), child.status())
        .await
        .context(format!("Process {} timed out", child.id()))?
        .context(format!(
            "Failed retrieving status for process {}",
            child.id()
        ))?;
    let mut stdout_buf = Vec::new();
    let mut stderr_buf = Vec::new();
    debug!("Fetching stdout and stderr for process {:?}", child);
    let stdout = child.stdout.as_mut().unwrap();
    let stderr = child.stderr.as_mut().unwrap();
    let read_stdout_future = stdout.read_to_end(&mut stdout_buf);
    let read_stderr_future = stderr.read_to_end(&mut stderr_buf);
    let (read_stdout, read_stderr) = futures::join!(read_stdout_future, read_stderr_future);
    read_stdout.context(format!("Failed reading from stdout of process {:?}", child))?;
    read_stderr.context(format!("Failed reading from stderr of process {:?}", child))?;
    let exit_status = status;
    let stdout = String::from_utf8_lossy(stdout_buf.as_slice());
    let stderr = String::from_utf8_lossy(stderr_buf.as_slice());
    debug!(
        "Runner launch with configuration {:?} produced output\nstdout:\n{}\nstderr:\n{}",
        config, stdout, stderr
    );
    if exit_status.success() {
        Ok(())
    } else {
        Err(anyhow!(
            "Runner launch with configuration {:?} failed with exit code {}\nstdout:\n{}\nstderr:\n{}",
            config,
            exit_status,
            stdout, stderr,
        ))
    }
}

struct PrintableJobVec<'a> {
    jobs: &'a Vec<&'a Job>,
}

impl Display for PrintableJobVec<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.jobs.len() >= 1 {
            let first = self.jobs.first().unwrap();
            write!(f, "{} ({})", first.name, first.id)?;
            for job in self.jobs.iter().skip(1) {
                write!(f, ", {} ({})", job.name, job.id)?;
            }
        }
        Ok(())
    }
}

async fn run_impl(paths: &cli::Paths, state: &MetaRunnerState) -> anyhow::Result<PollOutcome> {
    let pending: Vec<Job> = fetch_pending_project_jobs(&state.client, &state.project).await?;
    Ok(dispatch(paths, &state.config, &state.handled, pending).await)
}

/// Launches runners for the pending jobs that were not dispatched yet or are stranded
async fn dispatch(
    paths: &cli::Paths,
    config: &GitLabRunnersConfig,
    handled: &HandledJobs,
    pending: Vec<Job>,
) -> PollOutcome {
    // this unwrap can't fail because we ran check_config::check
    let launch = config.launch.as_ref().unwrap();
    let group_size = launch.group_size;
    let limited = limited_runners(config, &pending);
    let mut counted = limited.clone();
    if launch.count.is_some() {
        counted.extend(handled.launched_runners(&pending));
    }
    let active = count_launches(paths, config, counted, group_size).await;
    let released = handled.stranded(&pending, &active);
    if !released.is_empty() {
        info!(
            "No launch of their runner is active anymore, dispatching jobs {} again",
            PrintableJobVec {
                jobs: &pending
                    .iter()
                    .filter(|job| released.contains(&job.id))
                    .collect()
            }
        );
    }
    let jobs: Vec<Job> = pending
        .into_iter()
        .filter(|job| !handled.contains(job.id) || released.contains(&job.id))
        .collect();
    let free = count_free_slots(config, &limited, &active, group_size);
    let Assignment {
        assigned,
        deferred,
        unmatched,
    } = assign_jobs(&config.runners, jobs, &free);
    for job in &unmatched {
        warn!(
            "No runner matches job {} ({}) with tags {:?}, it will not be dispatched until restart",
            job.name, job.id, job.tags
        );
    }
    if !deferred.is_empty() {
        info!(
            "All matching runners are at their launch limit, deferring jobs {}",
            PrintableJobVec {
                jobs: &deferred.iter().collect()
            }
        );
    }
    // sort descending by priority
    let mut grouped_matched_jobs = assigned;
    grouped_matched_jobs.sort_by_key(|(_, instance, _)| instance.launch_priority);
    grouped_matched_jobs.reverse();
    // Dispatch jobs
    let mut queue = Vec::new();
    for (name, instance, jobs) in &grouped_matched_jobs {
        debug!(
            "Using runner {} {:?} to dispatch jobs {}",
            name,
            instance,
            PrintableJobVec {
                jobs: &jobs.iter().collect()
            }
        );
        queue.push(async move {
            join_all(
                (0..jobs.len())
                    .into_iter()
                    .chunks(group_size as usize)
                    .into_iter()
                    .map(|chunk| {
                        let count = chunk.count();
                        async move {
                            let instantiated_config =
                                expand_launch_config_template(paths, config, name, instance, count)
                                    .unwrap(); // this can't fail because we ran check_config::check
                            launch_runner(&instantiated_config).await
                        }
                    }),
            )
            .await
            .into_iter()
            .collect()
        });
    }
    // Collect results from dispatch
    let launch_results: Vec<Vec<anyhow::Result<_>>> = join_all(queue.into_iter()).await;
    let mut successful = Vec::new();
    for ((name, _, jobs), result) in grouped_matched_jobs.iter().zip(launch_results.iter()) {
        let job_chunks = jobs.iter().chunks(group_size as usize);
        let (success, failure): (Vec<_>, Vec<_>) = job_chunks
            .into_iter()
            .zip(result.into_iter())
            .partition_map(|(job_chunk, result)| match result {
                Ok(_) => Either::Left(job_chunk),
                Err(e) => Either::Right((job_chunk, e)),
            });
        if success.len() > 0 {
            let success_vec = success.into_iter().flatten().collect();
            info!(
                "Launched runner {} for jobs {} successfully",
                name,
                PrintableJobVec { jobs: &success_vec }
            );
            successful.extend(
                success_vec
                    .into_iter()
                    .map(|job| (job.id, name.to_string())),
            );
        }
        for f in failure {
            error!(
                "Failed launching runner {} for jobs {}, error message: {:?}",
                name,
                PrintableJobVec {
                    jobs: &f.0.into_iter().collect()
                },
                f.1
            )
        }
    }
    // ignore any jobs that we couldn't find a runner for, but retry deferred jobs
    PollOutcome {
        released,
        launched: successful,
        unmatched: unmatched.iter().map(|job| job.id).collect(),
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 8)]
pub async fn run(paths: cli::Paths) -> anyhow::Result<()> {
    check_config::check(&paths).context(PermanentError("Invalid configuration".into()))?;
    let mut state = initialize_with_retry(&paths).await?;
    let cancel_token = CancellationToken::new();
    let job_cancel_token = cancel_token.clone();

    let task = tokio::spawn(async move {
        let poll_duration = Duration::from_secs(state.config.poll.interval as u64);
        let mut timer = time::interval(poll_duration);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut access_failures = AccessFailureTracker::new(ACCESS_FAILURE_GRACE);
        loop {
            // Handle cancellation
            select! {
                _ = timer.tick().fuse() => (),
                _ =  job_cancel_token.cancelled().fuse() => {
                    info!("Poll task shutting down");
                    break
                }
            };
            // Actual poll loop
            info!("Polling for jobs...");
            let result = future::timeout(poll_duration, run_impl(&paths, &state)).await;
            match result {
                Ok(Ok(outcome)) => {
                    access_failures.record_success();
                    state.handled.apply(outcome)
                }
                Ok(Err(e)) => {
                    if is_access_failure(&e) && access_failures.record_failure(Instant::now()) {
                        return Err(e.context(access_refused()));
                    }
                    error!("Failed poll: {:?}", e)
                }
                Err(_) => error!("Poll timed out"),
            };
        }
        Ok(())
    });

    let shutdown = async {
        match signal::ctrl_c().await {
            Ok(()) => info!("Received shutdown signal (Ctrl+C), cancelling poll task"),
            Err(_) => error!("Failed to listen for shutdown signal, shutting down anyways."),
        }
    };
    supervise(task, shutdown, cancel_token).await
}

#[tokio::main(flavor = "multi_thread", worker_threads = 8)]
pub async fn run_single(paths: &cli::Paths) -> anyhow::Result<()> {
    check_config::check(paths)?;
    let state = initialize(paths).await?;
    run_impl(paths, &state).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{get_example_config, GitLabLaunchCountConfig, GitLabRunnerInstance};
    use crate::failure::{exit_code, PermanentError, EXIT_PERMANENT};
    use std::future::pending;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    fn count_config(
        executable: &str,
        args: &[&str],
        timeout: Option<u32>,
    ) -> GitLabLaunchCountConfig {
        GitLabLaunchCountConfig {
            executable: executable.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            timeout,
        }
    }

    #[test]
    fn parse_count_output_ignores_blank_lines() {
        assert_eq!(parse_count_output("1\n\n2\n  \n"), 2);
        assert_eq!(parse_count_output(""), 0);
        assert_eq!(parse_count_output("631475\n"), 1);
    }

    #[tokio::test]
    async fn count_runs_command() {
        let count = count_config("sh", &["-c", "echo a; echo b; echo"], None);
        let result = count_active_launches(&count, None).await;
        assert_eq!(result.unwrap(), 2);
    }

    #[tokio::test]
    async fn count_fails_on_error_exit() {
        let count = count_config("false", &[], None);
        assert!(count_active_launches(&count, None).await.is_err());
    }

    #[tokio::test]
    async fn count_fails_on_missing_executable() {
        let count = count_config("/nonexistent/squeue", &[], None);
        assert!(count_active_launches(&count, None).await.is_err());
    }

    #[tokio::test]
    async fn count_times_out() {
        let count = count_config("sleep", &["5"], Some(1));
        let start = Instant::now();
        assert!(count_active_launches(&count, None).await.is_err());
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn supervise_returns_task_error() {
        let task = tokio::spawn(async {
            Err(anyhow!("401 Unauthorized").context(PermanentError("token rejected".into())))
        });
        let result = supervise(task, pending::<()>(), CancellationToken::new()).await;
        assert_eq!(exit_code(&result.unwrap_err()), EXIT_PERMANENT);
    }

    #[tokio::test]
    async fn supervise_reports_panic() {
        let task = tokio::spawn(async {
            if true {
                panic!("bug in the poll task");
            }
            Ok(())
        });
        let result = supervise(task, pending::<()>(), CancellationToken::new()).await;
        assert_eq!(exit_code(&result.unwrap_err()), 1);
    }

    #[tokio::test]
    async fn supervise_reports_unexpected_end() {
        let task = tokio::spawn(async { Ok(()) });
        let result = supervise(task, pending::<()>(), CancellationToken::new()).await;
        assert_eq!(exit_code(&result.unwrap_err()), 1);
    }

    #[tokio::test]
    async fn supervise_cancels_on_shutdown() {
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            task_cancel.cancelled().await;
            Ok(())
        });
        let result = supervise(task, async {}, cancel.clone()).await;
        assert!(result.is_ok(), "{:?}", result);
        assert!(cancel.is_cancelled());
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "gitlab-meta-runner-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn test_paths(dir: &Path) -> cli::Paths {
        cli::Paths {
            config_file: dir.join("config.toml"),
            data_dir: dir.to_owned(),
            generated_config_file: None,
        }
    }

    /// A single runner `cpu`: each launch appends its name to `launches` in `dir`,
    /// and its active launches are the lines of `active-cpu` in `dir`
    fn poll_config(dir: &Path, max_launches: Option<usize>, count: bool) -> GitLabRunnersConfig {
        let dir = dir.to_str().unwrap();
        let mut config = get_example_config();
        config.runners = [(
            "cpu".to_owned(),
            GitLabRunnerInstance {
                tags: vec!["cpu".into()],
                launch_priority: None,
                match_priority: None,
                max_launches,
                config_variables: HashMap::new(),
            },
        )]
        .into_iter()
        .collect();
        let launch = config.launch.as_mut().unwrap();
        launch.executable = "sh".into();
        launch.args = vec!["-c".into(), format!("echo $NAME >> {}/launches", dir)];
        launch.stdin = None;
        launch.workdir = None;
        launch.count =
            count.then(|| count_config("cat", &[&format!("{}/active-$NAME", dir)], None));
        config
    }

    fn set_active(dir: &Path, launches: usize) {
        std::fs::write(dir.join("active-cpu"), "1\n".repeat(launches)).unwrap();
    }

    fn launches(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("launches")).map_or(0, |s| s.lines().count())
    }

    fn cpu_jobs(ids: &[u64]) -> Vec<Job> {
        ids.iter()
            .map(|id| Job {
                id: *id,
                name: format!("job-{}", id),
                tags: vec!["cpu".into()],
            })
            .collect()
    }

    fn launched(ids: &[u64]) -> Vec<(u64, String)> {
        ids.iter().map(|id| (*id, "cpu".to_owned())).collect()
    }

    #[tokio::test]
    async fn stranded_job_is_launched_again() {
        let dir = test_dir("stranded");
        let paths = test_paths(&dir);
        let config = poll_config(&dir, None, true);
        let mut handled = HandledJobs::default();

        set_active(&dir, 0);
        let outcome = dispatch(&paths, &config, &handled, cpu_jobs(&[1])).await;
        assert_eq!(outcome.launched, launched(&[1]));
        handled.apply(outcome);

        // the launch is queued or running, so it may still take the job
        set_active(&dir, 1);
        let outcome = dispatch(&paths, &config, &handled, cpu_jobs(&[1])).await;
        assert!(outcome.released.is_empty());
        assert!(outcome.launched.is_empty());
        handled.apply(outcome);
        assert_eq!(launches(&dir), 1);

        // the launch ended and the job is still pending
        set_active(&dir, 0);
        let outcome = dispatch(&paths, &config, &handled, cpu_jobs(&[1])).await;
        assert_eq!(outcome.released, vec![1]);
        assert_eq!(outcome.launched, launched(&[1]));
        handled.apply(outcome);
        assert_eq!(launches(&dir), 2);

        // the new launch is active, so the job is left to it
        set_active(&dir, 1);
        let outcome = dispatch(&paths, &config, &handled, cpu_jobs(&[1])).await;
        assert!(outcome.launched.is_empty());
        assert_eq!(launches(&dir), 2);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn job_taken_by_its_launch_is_not_launched_again() {
        let dir = test_dir("taken");
        let paths = test_paths(&dir);
        let config = poll_config(&dir, None, true);
        let mut handled = HandledJobs::default();

        set_active(&dir, 0);
        handled.apply(dispatch(&paths, &config, &handled, cpu_jobs(&[1])).await);
        // the job is running now, so it is no longer pending once its launch has ended
        let outcome = dispatch(&paths, &config, &handled, cpu_jobs(&[])).await;
        assert!(outcome.released.is_empty());
        assert!(outcome.launched.is_empty());
        assert_eq!(launches(&dir), 1);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn stranded_jobs_respect_the_launch_limit() {
        let dir = test_dir("limit");
        let paths = test_paths(&dir);
        let config = poll_config(&dir, Some(1), true);
        let mut handled = HandledJobs::default();

        set_active(&dir, 0);
        let outcome = dispatch(&paths, &config, &handled, cpu_jobs(&[1])).await;
        assert_eq!(outcome.launched, launched(&[1]));
        handled.apply(outcome);

        // job 2 waits for a free slot while the launch for job 1 is active
        set_active(&dir, 1);
        let outcome = dispatch(&paths, &config, &handled, cpu_jobs(&[1, 2])).await;
        assert!(outcome.launched.is_empty());
        handled.apply(outcome);

        // the launch took no job: the older job 1 gets the free slot
        set_active(&dir, 0);
        let outcome = dispatch(&paths, &config, &handled, cpu_jobs(&[1, 2])).await;
        assert_eq!(outcome.released, vec![1]);
        assert_eq!(outcome.launched, launched(&[1]));
        handled.apply(outcome);
        assert_eq!(launches(&dir), 2);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn launched_job_is_not_launched_again_without_count() {
        let dir = test_dir("nocount");
        let paths = test_paths(&dir);
        let config = poll_config(&dir, None, false);
        let mut handled = HandledJobs::default();

        handled.apply(dispatch(&paths, &config, &handled, cpu_jobs(&[1])).await);
        let outcome = dispatch(&paths, &config, &handled, cpu_jobs(&[1])).await;
        assert!(outcome.released.is_empty());
        assert!(outcome.launched.is_empty());
        assert_eq!(launches(&dir), 1);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn launched_job_is_kept_if_its_runner_cannot_be_counted() {
        let dir = test_dir("countfails");
        let paths = test_paths(&dir);
        let config = poll_config(&dir, None, true);
        let mut handled = HandledJobs::default();

        set_active(&dir, 0);
        handled.apply(dispatch(&paths, &config, &handled, cpu_jobs(&[1])).await);
        // a failing count must not be mistaken for no active launches
        std::fs::remove_file(dir.join("active-cpu")).unwrap();
        let outcome = dispatch(&paths, &config, &handled, cpu_jobs(&[1])).await;
        assert!(outcome.released.is_empty());
        assert!(outcome.launched.is_empty());
        assert_eq!(launches(&dir), 1);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
