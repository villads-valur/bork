//! What a card can show, worked out once from the project and left unstyled.
//! Each theme decides where and how to draw it, so the themes can't disagree
//! about which PRs a card has, what is wrong with them or what is loading.
//!
//! Themes destructure [`CardFacts`] without `..`, so a new fact fails to
//! build until every theme decides what to do with it.

use crate::app::{Project, UnreadReply};
use crate::attention::Attention;
use crate::stack::StackChecks;
use crate::types::{
    ChecksStatus, GithubStack, Issue, MergeBlocker, MergeQueueState, PrImportSource, PrState,
    PrStatus, ReportOutcome, ReviewDecision,
};
use crate::ui::card::pruned_indicator_text;

pub struct CardFacts<'a> {
    /// The card was imported because someone asked you to review its PR.
    pub review_request: bool,
    pub attention: Option<Attention>,
    /// What the card needs from you, when it counts toward the needs-you total.
    pub need: Option<Need>,
    pub agent: AgentReport<'a>,
    pub prs: CardPrs<'a>,
    /// Why a PR's status isn't known, or `None` while GitHub is still loading.
    pub missing_pr_status: Option<&'static str>,
    /// Unresolved review comments on the card's PRs.
    pub comments: u32,
    /// "pruned 3d ago" while the card's worktree is pruned.
    pub pruned: Option<String>,
    /// For a rolled-up orchestrator card: how many issues it hides and how
    /// many of those need you.
    pub roll_up: Option<(usize, usize)>,
}

/// What the agent last told the board, shown in place of its plain status.
#[derive(Clone, Copy)]
pub struct AgentReport<'a> {
    /// What a waiting agent asks.
    pub prompt: Option<&'a str>,
    /// A finished turn you haven't looked at.
    pub unread_reply: Option<UnreadReply<'a>>,
    /// Seconds since it said busy, when that is long ago with nothing since.
    pub quiet_for: Option<u64>,
    pub report: Option<WorkReport<'a>>,
}

#[derive(Clone, Copy)]
pub struct WorkReport<'a> {
    pub outcome: ReportOutcome,
    pub text: &'a str,
    /// `None` until the first session poll gives a clock.
    pub age_secs: Option<u64>,
}

/// The card's PRs.
pub enum CardPrs<'a> {
    /// No PRs, or no way to look them up (`gh` is missing).
    None,
    /// A stack card whose stack hasn't loaded.
    StackPending { number: u32 },
    /// A stack card; `members_known` is false until members' statuses load.
    Stack {
        stack: &'a GithubStack,
        members: Vec<CardPr<'a>>,
        members_known: bool,
        /// The members' CI, tallied by result.
        checks: StackChecks,
    },
    /// PRs linked to the card one by one, open ones first.
    Linked(Vec<CardPr<'a>>),
}

pub struct CardPr<'a> {
    pub number: u32,
    pub state: PrState,
    /// `None` when GitHub hasn't returned it (see `missing_pr_status`).
    pub status: Option<&'a PrStatus>,
}

impl<'a> CardFacts<'a> {
    /// `pr` is the PR found by the card's branch, if any.
    pub fn gather(project: &'a Project, issue: &'a Issue, pr: Option<&'a PrStatus>) -> Self {
        let live = &project.live;
        let attention = project.attention_for(issue);
        CardFacts {
            review_request: issue.primary_pr_import_source()
                == Some(PrImportSource::ReviewRequested),
            attention,
            need: Need::of(attention, project.comments_awaiting_you(issue)),
            agent: AgentReport {
                prompt: project.agent_prompt(issue),
                unread_reply: project.unread_reply(issue),
                quiet_for: project.agent_quiet_for(issue),
                report: project.agent_report(issue).map(|report| WorkReport {
                    outcome: report.outcome,
                    text: &report.text,
                    age_secs: live.polled_at.checked_sub(report.at / 1000),
                }),
            },
            prs: card_prs(project, issue, pr),
            missing_pr_status: (!live.github_loading()).then(|| live.missing_github_status()),
            comments: project.unresolved_comments(issue),
            pruned: pruned_indicator_text(issue),
            roll_up: project.roll_up_summary(issue),
        }
    }
}

/// What a card that needs you needs, from most to least urgent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    /// Something broke: CI, a review, the merge queue or the agent.
    Broken,
    /// Its PR can be merged.
    Ready,
    /// Anything else that waits on you, such as comments or a blocked agent.
    Waiting,
}

impl Need {
    /// What a card with `attention` and `comments_awaiting_you` needs, or
    /// `None` when it doesn't count toward the needs-you total (the same
    /// rule as `Project::needs_you`).
    pub fn of(attention: Option<Attention>, comments_awaiting_you: u32) -> Option<Self> {
        let attention = attention.filter(|attention| attention.needs_you());
        if attention.is_none() && comments_awaiting_you == 0 {
            return None;
        }
        Some(match attention {
            Some(
                Attention::ChecksFailing
                | Attention::ChangesRequested
                | Attention::ChecksAndChanges
                | Attention::AgentError
                | Attention::Queue(MergeQueueState::Failed),
            ) => Self::Broken,
            Some(Attention::ReadyToMerge) => Self::Ready,
            _ => Self::Waiting,
        })
    }
}

/// What's wrong with an open PR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrProblem {
    ChecksFailed,
    ChangesRequested,
    ChecksFailedAndChangesRequested,
    Conflict,
    QueueFailed,
}

impl PrProblem {
    /// What's wrong with `pr`, or `None` when it's closed or nothing is.
    pub fn of(pr: &PrStatus) -> Option<Self> {
        if pr.state != PrState::Open {
            return None;
        }
        // While the queue holds the PR, its checks are the queue's run, so
        // only the queue's own result counts (as in `pr_attention`).
        if let Some(queue) = pr.merge_queue {
            return (queue == MergeQueueState::Failed).then_some(Self::QueueFailed);
        }
        let failing = matches!(pr.checks, Some(ChecksStatus::Failure | ChecksStatus::Error));
        let changes = pr.review == Some(ReviewDecision::ChangesRequested);
        match (failing, changes) {
            (true, true) => return Some(Self::ChecksFailedAndChangesRequested),
            (true, false) => return Some(Self::ChecksFailed),
            (false, true) => return Some(Self::ChangesRequested),
            (false, false) => {}
        }
        (pr.merge_blocker == Some(MergeBlocker::Conflicts)).then_some(Self::Conflict)
    }
}

/// Where an open PR without problems stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrProgress {
    Draft,
    ReviewPending,
    ChecksRunning,
    Approved,
}

impl PrProgress {
    /// `None` while the merge queue holds the PR: the queue reports on it.
    pub fn of(pr: &PrStatus) -> Option<Self> {
        if pr.merge_queue.is_some() {
            return None;
        }
        if pr.is_draft {
            return Some(Self::Draft);
        }
        if pr.review == Some(ReviewDecision::ReviewRequired) {
            return Some(Self::ReviewPending);
        }
        if pr.checks == Some(ChecksStatus::Pending) {
            return Some(Self::ChecksRunning);
        }
        (pr.review == Some(ReviewDecision::Approved)).then_some(Self::Approved)
    }
}

/// How a card's PRs stand together.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PrTally {
    pub merged: usize,
    /// Open PRs without problems whose CI is still running.
    pub checks_running: usize,
    /// Open PRs with a problem, by number, in the card's PR order.
    pub problems: Vec<(u32, PrProblem)>,
}

impl PrTally {
    pub fn of(prs: &[CardPr]) -> Self {
        let mut tally = Self::default();
        for card_pr in prs {
            if card_pr.state == PrState::Merged {
                tally.merged += 1;
            }
            let Some(pr) = card_pr.status.filter(|_| card_pr.state == PrState::Open) else {
                continue;
            };
            match PrProblem::of(pr) {
                Some(problem) => tally.problems.push((pr.number, problem)),
                None => {
                    // A queued PR's checks are the queue's run.
                    tally.checks_running += usize::from(
                        pr.merge_queue.is_none() && pr.checks == Some(ChecksStatus::Pending),
                    )
                }
            }
        }
        tally
    }
}

fn card_prs<'a>(project: &'a Project, issue: &'a Issue, pr: Option<&'a PrStatus>) -> CardPrs<'a> {
    if project.live.gh_missing {
        return CardPrs::None;
    }
    let card_pr = |number: u32, state: PrState| CardPr {
        number,
        state,
        status: project
            .pr_by_number(number)
            .or_else(|| pr.filter(|pr| pr.number == number)),
    };
    if let Some(number) = issue
        .github_stack
        .filter(|_| !project.live.stacks_unsupported)
    {
        let Some(stack) = project.attached_stack(issue) else {
            return CardPrs::StackPending { number };
        };
        return CardPrs::Stack {
            stack,
            members: project
                .detail_members(issue)
                .into_iter()
                .map(|member| card_pr(member.number, member.state))
                .collect(),
            members_known: project.live.stacks_available,
            checks: project.stack_checks(stack),
        };
    }
    let mut linked: Vec<CardPr> = project
        .linked_pr_members(issue)
        .into_iter()
        .map(|member| card_pr(member.number, member.state))
        .collect();
    // A PR found by the card's branch, when none is linked.
    if let (true, Some(pr)) = (linked.is_empty(), pr) {
        linked.push(card_pr(pr.number, pr.state));
    }
    if linked.is_empty() {
        return CardPrs::None;
    }
    CardPrs::Linked(linked)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_pr(number: u32) -> PrStatus {
        PrStatus {
            number,
            title: format!("PR #{number}"),
            url: String::new(),
            author: "testuser".into(),
            state: PrState::Open,
            is_draft: false,
            checks: Some(ChecksStatus::Success),
            review: Some(ReviewDecision::Approved),
            additions: 10,
            deletions: 5,
            head_branch: format!("branch-{number}"),
            is_cross_repository: false,
            merge_blocker: None,
            merge_queue: None,
            unresolved_threads: 0,
            unresolved_threads_by_you: 0,
            updated_at: String::new(),
        }
    }

    #[test]
    fn pr_problem_names_what_is_wrong_with_an_open_pr() {
        let failing = Some(ChecksStatus::Failure);
        let changes = Some(ReviewDecision::ChangesRequested);
        let conflicts = Some(MergeBlocker::Conflicts);
        let queue_failed = Some(MergeQueueState::Failed);
        let cases = [
            (None, None, None, None, None),
            (failing, None, None, None, Some(PrProblem::ChecksFailed)),
            (
                Some(ChecksStatus::Error),
                None,
                None,
                None,
                Some(PrProblem::ChecksFailed),
            ),
            (None, changes, None, None, Some(PrProblem::ChangesRequested)),
            (
                failing,
                changes,
                None,
                None,
                Some(PrProblem::ChecksFailedAndChangesRequested),
            ),
            (None, None, conflicts, None, Some(PrProblem::Conflict)),
            (
                failing,
                None,
                conflicts,
                None,
                Some(PrProblem::ChecksFailed),
            ),
            (None, None, None, queue_failed, Some(PrProblem::QueueFailed)),
        ];
        for (checks, review, blocker, queue, expected) in cases {
            let mut pr = open_pr(1);
            pr.checks = checks.or(pr.checks);
            pr.review = review.or(pr.review);
            pr.merge_blocker = blocker;
            pr.merge_queue = queue;
            assert_eq!(
                PrProblem::of(&pr),
                expected,
                "{checks:?} {review:?} {blocker:?} {queue:?}"
            );
        }
    }

    #[test]
    fn pr_problem_reads_the_queue_before_ci() {
        // While the queue holds a PR, its checks are the queue's run.
        for (queue, expected) in [
            (MergeQueueState::Failed, Some(PrProblem::QueueFailed)),
            (MergeQueueState::Testing, None),
            (MergeQueueState::Queued, None),
            (MergeQueueState::Cancelled, None),
        ] {
            let mut pr = open_pr(1);
            pr.checks = Some(ChecksStatus::Failure);
            pr.merge_queue = Some(queue);
            assert_eq!(PrProblem::of(&pr), expected, "{queue:?}");
        }
    }

    #[test]
    fn pr_problem_is_none_for_a_closed_or_merged_pr() {
        for state in [PrState::Closed, PrState::Merged] {
            let mut pr = open_pr(1);
            pr.state = state;
            pr.checks = Some(ChecksStatus::Failure);
            assert_eq!(PrProblem::of(&pr), None, "{state:?}");
        }
    }

    #[test]
    fn pr_progress_leaves_a_queued_pr_to_the_queue() {
        let mut pr = open_pr(1);
        pr.checks = Some(ChecksStatus::Pending);
        assert_eq!(PrProgress::of(&pr), Some(PrProgress::ChecksRunning));

        pr.merge_queue = Some(MergeQueueState::Testing);
        assert_eq!(PrProgress::of(&pr), None);
    }

    #[test]
    fn pr_tally_counts_merged_running_and_problem_prs() {
        let mut failing = open_pr(1);
        failing.checks = Some(ChecksStatus::Failure);
        let mut running = open_pr(2);
        running.checks = Some(ChecksStatus::Pending);
        let mut queued = open_pr(3);
        queued.checks = Some(ChecksStatus::Pending);
        queued.merge_queue = Some(MergeQueueState::Testing);
        let mut conflicting = open_pr(4);
        conflicting.merge_blocker = Some(MergeBlocker::Conflicts);
        let clean = open_pr(5);
        fn card_pr(pr: &PrStatus) -> CardPr<'_> {
            CardPr {
                number: pr.number,
                state: PrState::Open,
                status: Some(pr),
            }
        }
        let prs = [
            card_pr(&failing),
            card_pr(&running),
            card_pr(&queued),
            CardPr {
                number: 6,
                state: PrState::Merged,
                status: None,
            },
            card_pr(&conflicting),
            card_pr(&clean),
            // Not loaded yet: counted nowhere.
            CardPr {
                number: 7,
                state: PrState::Open,
                status: None,
            },
        ];

        assert_eq!(
            PrTally::of(&prs),
            PrTally {
                merged: 1,
                checks_running: 1,
                problems: vec![(1, PrProblem::ChecksFailed), (4, PrProblem::Conflict)],
            }
        );
    }

    #[test]
    fn need_ranks_what_a_card_needs_from_you() {
        let cases = [
            (None, 0, None),
            (None, 2, Some(Need::Waiting)),
            (Some(Attention::ChecksFailing), 0, Some(Need::Broken)),
            (Some(Attention::ChangesRequested), 0, Some(Need::Broken)),
            (Some(Attention::ChecksAndChanges), 0, Some(Need::Broken)),
            (Some(Attention::AgentError), 0, Some(Need::Broken)),
            (
                Some(Attention::Queue(MergeQueueState::Failed)),
                0,
                Some(Need::Broken),
            ),
            (Some(Attention::ReadyToMerge), 0, Some(Need::Ready)),
            (Some(Attention::AgentQuestion), 0, Some(Need::Waiting)),
            (Some(Attention::AgentApproval), 0, Some(Need::Waiting)),
            (
                Some(Attention::Queue(MergeQueueState::Cancelled)),
                0,
                Some(Need::Waiting),
            ),
            // A queue run in progress doesn't need you, but comments do.
            (Some(Attention::Queue(MergeQueueState::Testing)), 0, None),
            (
                Some(Attention::Queue(MergeQueueState::Testing)),
                1,
                Some(Need::Waiting),
            ),
        ];
        for (attention, comments_awaiting_you, expected) in cases {
            assert_eq!(
                Need::of(attention, comments_awaiting_you),
                expected,
                "{attention:?} {comments_awaiting_you}"
            );
        }
    }
}
