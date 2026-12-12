use std::fmt::Write;

use glitch_stats::{adaptive_scoring::Report, scoring::LabelSource};
use serde::Deserialize;

use crate::{
    adaptive_study::{ARCHIVED_REPORT_KEY, SYNTHETIC_REPORT_KEY},
    runner::{DeclaredCell, Outcome},
    tearsheet::html_text,
};

pub(super) fn tables(
    cells: &[DeclaredCell],
    outcomes: &[Outcome],
) -> Result<String, std::fmt::Error> {
    let mut html = String::new();
    for (cell, outcome) in cells.iter().zip(outcomes) {
        let Outcome::Completed { metrics } = outcome else {
            continue;
        };
        let Some(report) = [SYNTHETIC_REPORT_KEY, ARCHIVED_REPORT_KEY]
            .iter()
            .filter_map(|&key| metrics.get(key))
            .find_map(|value| Report::deserialize(value).ok())
            .filter(|report| !report.scoring.bins.is_empty())
        else {
            continue;
        };
        let label_source = match report.scoring.label_source {
            LabelSource::Synthetic => "Synthetic",
            LabelSource::HyperliquidProxy => "Hyperliquid proxy",
            LabelSource::PolymarketSettlement => "Polymarket settlement",
        };
        write!(
            html,
            "<h2>{}</h2><p>Label source: {label_source}</p><table>\
             <caption>Reliability bins</caption><thead><tr>\
             <th scope=\"col\">Bin index</th><th scope=\"col\">Count</th>\
             <th scope=\"col\">Mean forecast probability</th><th scope=\"col\">Observed rate</th>\
             </tr></thead><tbody>",
            html_text(cell.id())
        )?;
        for bin in report.scoring.bins {
            write!(
                html,
                "<tr><th scope=\"row\">{}</th><td>{}</td><td>{}</td><td>{}</td></tr>",
                bin.bin_index, bin.count, bin.mean_probability, bin.observed_rate,
            )?;
        }
        html.push_str("</tbody></table>");
    }
    Ok(html)
}
