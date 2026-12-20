//! What a card can show, worked out once from the project and left unstyled.
//! Each theme decides where and how to draw it, so the themes can't disagree
//! about which PRs a card has, what is wrong with them or what is loading.
//!
//! Themes destructure [`CardFacts`] without `..`, so a new fact fails to
//! build until every theme decides what to do with it.

use crate::app::Project;
use crate::attention::Attention;
use crate::stack::StackChecks;
use crate::types::Issue;
use crate::types::{GithubStack, PrImportSource, PrState, PrStatus};
use crate::ui::card::pruned_indicator_text;

pub struct CardFacts<'a> {
    /// The card was imported because someone asked you to review its PR.
    pub review_request: bool,
    pub attention: Option<Attention>,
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
    /// The last line of a finished turn you haven't looked at.
    pub unread_reply: Option<&'a str>,
    /// It said busy long ago and nothing since.
    pub busy_is_stale: bool,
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
        CardFacts {
            review_request: issue.primary_pr_import_source()
                == Some(PrImportSource::ReviewRequested),
            attention: project.attention_for(issue),
            agent: AgentReport {
                prompt: project.agent_prompt(issue),
                unread_reply: project.unread_reply(issue),
                busy_is_stale: project.agent_busy_is_stale(issue),
            },
            prs: card_prs(project, issue, pr),
            missing_pr_status: (!live.github_loading()).then(|| live.missing_github_status()),
            comments: project.unresolved_comments(issue),
            pruned: pruned_indicator_text(issue),
            roll_up: project.roll_up_summary(issue),
        }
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
