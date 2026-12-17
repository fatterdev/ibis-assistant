//! Text/JSON rendering for the health CLI (WQ-14 T0.2).

use ibis_core::health::{HealthSection, HealthSnapshot, HealthStatus, MetricName, MetricSample};

use super::dynamics::DynamicsReport;

pub fn status_line(snapshot: &HealthSnapshot) -> String {
    let db = value(snapshot, MetricName::RuntimeDbLatencyMs)
        .map(|value| format!("{value:.1}ms"))
        .unwrap_or_else(|| "n/a".to_string());
    let memory = value(snapshot, MetricName::MemoryCurrentCount)
        .map(|value| format!("{value:.0}"))
        .unwrap_or_else(|| "n/a".to_string());
    let pending = value(snapshot, MetricName::MemoryPendingReviewCount)
        .map(|value| format!("{value:.0}"))
        .unwrap_or_else(|| "n/a".to_string());
    format!(
        "{} · db={} · mem={} · pending={} · advice=0",
        snapshot.status.as_str(),
        db,
        memory,
        pending
    )
}

pub fn exit_code(snapshot: &HealthSnapshot) -> i32 {
    match snapshot.status {
        HealthStatus::Ok => 0,
        HealthStatus::Degraded | HealthStatus::Disabled => 1,
        HealthStatus::Error => 2,
    }
}

pub fn section_from_str(value: &str) -> Option<HealthSection> {
    match value.trim().to_ascii_lowercase().as_str() {
        "memory" => Some(HealthSection::Memory),
        "usage" => Some(HealthSection::Usage),
        "efficacy" => Some(HealthSection::Efficacy),
        "storage" => Some(HealthSection::Storage),
        "git" => Some(HealthSection::Git),
        "ai" => Some(HealthSection::Ai),
        "runtime" => Some(HealthSection::Runtime),
        _ => None,
    }
}

fn value(snapshot: &HealthSnapshot, name: MetricName) -> Option<f64> {
    snapshot
        .sections
        .values()
        .flat_map(|samples| samples.iter())
        .find(|sample| sample.name == name)
        .map(|sample| sample.value)
}

fn sample_line(sample: &MetricSample) -> String {
    let mut labels = Vec::new();
    if let Some(project) = &sample.project {
        labels.push(format!("project={project}"));
    }
    for (key, value) in &sample.labels {
        labels.push(format!("{}={value}", key.as_str()));
    }
    let suffix = if labels.is_empty() {
        String::new()
    } else {
        format!(" [{}]", labels.join(", "))
    };
    format!("  {} = {}{}", sample.name.as_str(), sample.value, suffix)
}

pub fn render_text(snapshot: &HealthSnapshot, only: Option<HealthSection>) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "HEALTH {} ({}) version={} role={} generated_at={}\n",
        snapshot.status.as_str(),
        snapshot.scope.as_str(),
        snapshot.version,
        snapshot.role,
        snapshot.generated_at
    ));
    if let Some(project) = &snapshot.project {
        out.push_str(&format!("project: {project}\n"));
    }
    for section in HealthSection::ALL {
        if let Some(only) = only {
            if *section != only {
                continue;
            }
        }
        let samples = snapshot.section(*section);
        if samples.is_empty() {
            continue;
        }
        out.push_str(&format!("\n{}\n", section.as_str().to_ascii_uppercase()));
        for sample in samples {
            out.push_str(&sample_line(sample));
            out.push('\n');
        }
    }
    if !snapshot.warnings.is_empty() {
        out.push_str("\nWARNINGS\n");
        for warning in &snapshot.warnings {
            out.push_str(&format!("  {warning}\n"));
        }
    }
    out
}

pub fn render_dynamics_text(report: &DynamicsReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "DYNAMICS {} window={}d generated_at={}\n",
        report.status, report.window_days, report.generated_at
    ));
    out.push_str(&format!(
        "\nACCESS\n  events={} distinct_memories={} distinct_sessions={}\n",
        report.access.events, report.access.distinct_memories, report.access.distinct_sessions
    ));
    for top in &report.access.top_memories {
        out.push_str(&format!("  top {} = {}\n", top.memory, top.hits));
    }
    out.push_str(&format!(
        "\nCO-ACTIVATION\n  edges={} total={} avg_weight={:.4} avg_glial={:.4}\n",
        report.co_activation.edges,
        report.co_activation.total_coactivations,
        report.co_activation.avg_synaptic_weight,
        report.co_activation.avg_glial_trace
    ));
    out.push_str(&format!(
        "\nMEMORY\n  total={} pinned={} never_accessed={} avg_access={:.2} max_access={}\n",
        report.memory.total,
        report.memory.pinned,
        report.memory.never_accessed,
        report.memory.avg_access_count,
        report.memory.max_access_count
    ));
    out.push_str(&format!(
        "  slow_current={} decayed={} reflections={}/{} avg_surprise={:.4} avg_momentum={:.4}\n",
        report.memory.slow_current,
        report.memory.decayed,
        report.memory.reflections_completed,
        report.memory.reflections_total,
        report.memory.avg_surprise,
        report.memory.avg_momentum
    ));
    for (tier, count) in &report.memory.by_tier {
        out.push_str(&format!("  tier {tier} = {count}\n"));
    }
    if !report.warnings.is_empty() {
        out.push_str("\nWARNINGS\n");
        for warning in &report.warnings {
            out.push_str(&format!("  {warning}\n"));
        }
    }
    out
}
