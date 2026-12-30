use crate::opencode::Usage;
use crate::run::{Outcome, RunRecord, TeamRecord};
use anyhow::{Context, Result};
use std::path::PathBuf;

#[derive(Debug, Default, Clone)]
struct RoleStats {
    calls: u32,
    cost_usd: f64,
    input_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
}

impl RoleStats {
    fn add(&mut self, usage: &Usage) {
        self.calls += 1;
        self.cost_usd += usage.cost_usd;
        self.input_tokens += usage.input_tokens;
        self.output_tokens += usage.output_tokens;
        self.reasoning_tokens += usage.reasoning_tokens;
        self.cache_read_tokens += usage.cache_read_tokens;
        self.cache_write_tokens += usage.cache_write_tokens;
    }
}

pub fn print_stats(run_ref: &str) -> Result<()> {
    let record = load_run(run_ref)?;

    let mut main = RoleStats::default();
    let mut planner = RoleStats::default();
    let mut implementer = RoleStats::default();
    let mut reviewer = RoleStats::default();
    let mut triage = RoleStats::default();

    if let Some(usage) = &record.main_usage {
        main.add(usage);
    }
    if let Some(usage) = &record.main_report_usage {
        main.add(usage);
    }
    for team in &record.teams {
        collect_roles(
            team,
            &mut planner,
            &mut implementer,
            &mut reviewer,
            &mut triage,
        );
    }

    let roles = [
        ("main", &main),
        ("planner", &planner),
        ("implementer", &implementer),
        ("reviewer", &reviewer),
        ("triage", &triage),
    ];
    let total_cost: f64 = roles.iter().map(|(_, r)| r.cost_usd).sum();
    let total_calls: u32 = roles.iter().map(|(_, r)| r.calls).sum();
    let total_input: u64 = roles.iter().map(|(_, r)| r.input_tokens).sum();
    let total_output: u64 = roles.iter().map(|(_, r)| r.output_tokens).sum();
    let total_reasoning: u64 = roles.iter().map(|(_, r)| r.reasoning_tokens).sum();
    let total_cache_read: u64 = roles.iter().map(|(_, r)| r.cache_read_tokens).sum();
    let total_cache_write: u64 = roles.iter().map(|(_, r)| r.cache_write_tokens).sum();

    let outcome = record
        .outcome
        .as_ref()
        .map(Outcome::describe)
        .unwrap_or_else(|| "in progress".to_string());
    println!("Run {} — {}", record.run_id, outcome);
    println!(
        "Total: ${total_cost:.4} across {total_calls} turns | tokens in {total_input}, out {total_output}, reasoning {total_reasoning}, cache read {total_cache_read}, write {total_cache_write}"
    );
    println!();
    println!("By role:");
    for (name, stats) in roles {
        println!(
            "  {name:<12} ${:<8.4} turns {:<3} in {:<9} out {:<7} reasoning {:<7} cache read {:<8} write {}",
            stats.cost_usd,
            stats.calls,
            stats.input_tokens,
            stats.output_tokens,
            stats.reasoning_tokens,
            stats.cache_read_tokens,
            stats.cache_write_tokens
        );
    }
    println!();
    println!("Teams:");
    for team in &record.teams {
        print_team(team, 0);
    }
    Ok(())
}

fn load_run(run_ref: &str) -> Result<RunRecord> {
    let path = if run_ref.ends_with(".json") || run_ref.contains('/') {
        PathBuf::from(run_ref)
    } else {
        let home = std::env::var_os("HOME").context("HOME is not set")?;
        PathBuf::from(home)
            .join(".helm")
            .join("runs")
            .join(run_ref)
            .join("run.json")
    };
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))
}

fn collect_roles(
    team: &TeamRecord,
    planner: &mut RoleStats,
    implementer: &mut RoleStats,
    reviewer: &mut RoleStats,
    triage: &mut RoleStats,
) {
    if let Some(usage) = &team.planner_usage {
        planner.add(usage);
    }
    if let Some(usage) = &team.triage_usage {
        triage.add(usage);
    }
    if let Some(usage) = &team.triage_review_usage {
        reviewer.add(usage);
    }
    for round in &team.rounds {
        if let Some(usage) = &round.implementer_usage {
            implementer.add(usage);
        }
        if let Some(usage) = &round.reviewer_usage {
            reviewer.add(usage);
        }
    }
    for child in &team.children {
        collect_roles(child, planner, implementer, reviewer, triage);
    }
}

fn team_cost(team: &TeamRecord) -> (f64, f64, f64, f64, f64) {
    let planner = team
        .planner_usage
        .as_ref()
        .map(|u| u.cost_usd)
        .unwrap_or(0.0);
    let mut implementer = 0.0;
    let mut reviewer = 0.0;
    for round in &team.rounds {
        implementer += round
            .implementer_usage
            .as_ref()
            .map(|u| u.cost_usd)
            .unwrap_or(0.0);
        reviewer += round
            .reviewer_usage
            .as_ref()
            .map(|u| u.cost_usd)
            .unwrap_or(0.0);
    }
    let triage = team
        .triage_usage
        .as_ref()
        .map(|u| u.cost_usd)
        .unwrap_or(0.0)
        + team
            .triage_review_usage
            .as_ref()
            .map(|u| u.cost_usd)
            .unwrap_or(0.0);
    let own = planner + implementer + reviewer + triage;
    let subtree = own
        + team
            .children
            .iter()
            .map(|child| team_cost(child).4)
            .sum::<f64>();
    (planner, implementer, reviewer, triage, subtree)
}

fn print_team(team: &TeamRecord, indent: usize) {
    let (planner, implementer, reviewer, triage, subtree) = team_cost(team);
    let own = planner + implementer + reviewer + triage;
    let outcome = team
        .outcome
        .as_ref()
        .map(Outcome::describe)
        .unwrap_or_else(|| "pending".to_string());
    let pad = "  ".repeat(indent + 1);
    println!(
        "{pad}{} [{}] {} — ${own:.4} (planner ${planner:.4}, implementer ${implementer:.4}, reviewer ${reviewer:.4}, triage ${triage:.4}) subtree ${subtree:.4}",
        team.team_id, outcome, team.title
    );
    for child in &team.children {
        print_team(child, indent + 1);
    }
}
