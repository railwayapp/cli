//! The page the router serves at `http://<project>.localhost`: the project drawn as a canvas, with every local
//! address and every reference between resources.

use std::collections::HashMap;

use super::super::base::js::number_string;
use super::super::compose::plan::{LocalPlan, LocalService};
use super::super::types::ServiceKind;

const CARD_W: f64 = 256.0;
const CARD_H: f64 = 104.0;
const GAP_X: f64 = 190.0;
const GAP_Y: f64 = 20.0;
const PAD: f64 = 28.0;
/// Room left of the services column for service-to-service arcs.
const GUTTER: f64 = 64.0;

struct Card {
    id: String,
    name: String,
    kind: String,
    lines: Vec<String>,
    href: Option<String>,
    address: Option<String>,
    column: usize,
}

#[derive(Clone, Copy)]
struct At {
    x: f64,
    y: f64,
    column: usize,
}

fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            other => out.push(other),
        }
    }
    out
}

fn service_card(service: &LocalService) -> Card {
    let mut lines = Vec::new();
    match &service.build {
        Some(build) => lines.push(format!("built with {}", build.builder.as_str())),
        None => lines.push(
            service
                .image
                .strip_prefix("ghcr.io/")
                .unwrap_or(&service.image)
                .to_string(),
        ),
    }
    let mut extras: Vec<String> = Vec::new();
    if let Some(cron) = &service.cron {
        extras.push(format!("cron {cron}"));
    }
    if !service.pre_deploy.is_empty() {
        extras.push("pre-deploy".into());
    }
    if let Some(path) = service.healthcheck.as_ref().and_then(|h| h.path.as_ref()) {
        extras.push(format!("health {path}"));
    }
    if service.replicas > 1 {
        extras.push(format!("{} replicas", service.replicas));
    }
    if !service.volumes.is_empty() {
        extras.push("volume".into());
    }
    if !extras.is_empty() {
        lines.push(extras.join(" · "));
    }
    let kind = if service.kind == ServiceKind::Database {
        service.engine.clone().unwrap_or_else(|| "database".into())
    } else if service.cron.is_some() {
        "cron".into()
    } else if service.kind == ServiceKind::Code {
        "service".into()
    } else {
        service.kind.as_str().to_string()
    };
    let column = usize::from(service.kind == ServiceKind::Database);
    let card = |href: Option<String>, address: Option<String>| Card {
        id: service.name.clone(),
        name: service.name.clone(),
        kind: kind.clone(),
        lines: lines.clone(),
        href,
        address,
        column,
    };
    if let Some(domain) = &service.public_domain {
        return card(service.public_url.clone(), Some(domain.clone()));
    }
    if let Some(tcp) = service.tcp.first() {
        return card(None, Some(format!("localhost:{}", tcp.host)));
    }
    card(None, None)
}

/// The canvas page, each resource a card and each reference an arrow. Pure.
pub fn render_site(plan: &LocalPlan) -> String {
    let cards = cards_of(plan);
    let (position, width, height) = lay_out(&cards);
    let references = references_of(plan);
    let paths = edge_paths(&references, &position);
    let card_html = cards_html(&cards, &position);
    let rows = reference_rows(&references);
    let project = esc(&plan.project);
    let environment = esc(&plan.environment);
    let main_width = number_string(width.max(720.0) + 48.0);
    let (w, h, card_w, card_h) = (
        number_string(width),
        number_string(height),
        number_string(CARD_W),
        number_string(CARD_H),
    );
    format!(
        r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{project} · local</title>
<style>
  :root {{ color-scheme: light dark; --bg:#f6f5f8; --dots:#dcd9e4; --card:#ffffff; --line:#e1dee9; --text:#17141f; --muted:#6f6a80; --accent:#7c3aed; --edge:#a79bc4; --ok:#15803d; }}
  @media (prefers-color-scheme: dark) {{ :root {{ --bg:#13111c; --dots:#262235; --card:#1d1a2a; --line:#2f2a43; --text:#f2f0f8; --muted:#9b95b0; --accent:#b79cff; --edge:#5d5480; --ok:#4ade80; }} }}
  * {{ box-sizing: border-box; }}
  body {{ margin: 0; font: 14px/1.45 ui-sans-serif, system-ui, -apple-system, "Segoe UI", sans-serif; color: var(--text); background: var(--bg); }}
  main {{ max-width: {main_width}px; margin: 0 auto; padding: 32px 24px 56px; }}
  h1 {{ font-size: 22px; margin: 0; letter-spacing: -0.01em; }}
  .sub {{ color: var(--muted); margin: 4px 0 24px; }}
  .sub code, td, .addr {{ font-family: ui-monospace, "SF Mono", Menlo, monospace; font-size: 12.5px; }}
  .scroll {{ overflow-x: auto; border: 1px solid var(--line); border-radius: 14px; background: radial-gradient(var(--dots) 1px, transparent 1px) 0 0 / 18px 18px, var(--bg); }}
  .canvas {{ position: relative; width: {w}px; height: {h}px; margin: 0 auto; }}
  svg {{ position: absolute; inset: 0; }}
  svg path {{ fill: none; stroke: var(--edge); stroke-width: 1.5; }}
  svg marker path {{ fill: var(--edge); stroke: none; }}
  .card {{ position: absolute; width: {card_w}px; height: {card_h}px; padding: 12px 14px; background: var(--card); border: 1px solid var(--line); border-radius: 12px; box-shadow: 0 1px 2px rgb(0 0 0 / 0.06); display: flex; flex-direction: column; }}
  .card header {{ display: flex; justify-content: space-between; align-items: baseline; gap: 8px; }}
  .name {{ font-weight: 650; font-size: 15px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }}
  .kind {{ font-size: 11px; text-transform: uppercase; letter-spacing: 0.06em; color: var(--muted); white-space: nowrap; }}
  .card p {{ margin: 4px 0 0; color: var(--muted); font-size: 12.5px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }}
  .addr {{ margin-top: auto; color: var(--accent); text-decoration: none; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }}
  a.addr:hover {{ text-decoration: underline; }}
  .addr.none {{ color: var(--muted); }}
  h2 {{ font-size: 13px; text-transform: uppercase; letter-spacing: 0.06em; color: var(--muted); margin: 32px 0 10px; }}
  table {{ border-collapse: collapse; }}
  td {{ padding: 3px 10px 3px 0; color: var(--muted); }}
  td b {{ color: var(--text); font-weight: 600; }}
  td.arrow {{ color: var(--edge); }}
  footer {{ margin-top: 32px; color: var(--muted); font-size: 12.5px; }}
</style>
</head>
<body>
<main>
  <h1>{project}</h1>
  <p class="sub">Running locally from <code>.railway/railway.ts</code>, evaluated as environment <code>{environment}</code>.</p>
  <div class="scroll">
    <div class="canvas">
      <svg viewBox="0 0 {w} {h}" aria-hidden="true">
        <defs><marker id="arrow" viewBox="0 0 8 8" refX="7" refY="4" markerWidth="7" markerHeight="7" orient="auto"><path d="M0 0 8 4 0 8z"/></marker></defs>
      {paths}
      </svg>
      {card_html}
    </div>
  </div>
  <h2>References</h2>
  <table>
        {rows}
  </table>
  <footer>Written by <code>railway stack serve</code>. An arrow means a variable on the left resource reads a value from the right one.</footer>
</main>
</body>
</html>
"##
    )
}

/// A card for each service, then one for each bucket (on the data side).
fn cards_of(plan: &LocalPlan) -> Vec<Card> {
    let mut cards: Vec<Card> = plan.services.iter().map(service_card).collect();
    for bucket in &plan.buckets {
        let address = plan
            .storage
            .as_ref()
            .map(|s| s.host_endpoint.replacen("http://", "", 1))
            .unwrap_or_default();
        cards.push(Card {
            id: bucket.name.clone(),
            name: bucket.name.clone(),
            kind: "bucket".into(),
            lines: vec![format!("S3-compatible · {}", bucket.bucket)],
            href: None,
            address: Some(address),
            column: 1,
        });
    }
    cards
}

/// Two columns: what runs code on the left, what holds data on the right. Each card's place, and the canvas's
/// width and height.
fn lay_out(cards: &[Card]) -> (HashMap<String, At>, f64, f64) {
    let columns: [Vec<&Card>; 2] = [
        cards.iter().filter(|c| c.column == 0).collect(),
        cards.iter().filter(|c| c.column == 1).collect(),
    ];
    let mut position: HashMap<String, At> = HashMap::new();
    let tallest = columns.iter().map(Vec::len).max().unwrap_or(0).max(1) as f64;
    let height = PAD * 2.0 + tallest * CARD_H + (tallest - 1.0) * GAP_Y;
    for (index, column) in columns.iter().enumerate() {
        let count = column.len() as f64;
        let used = count * CARD_H + (count - 1.0).max(0.0) * GAP_Y;
        for (row, card) in column.iter().enumerate() {
            position.insert(
                card.id.clone(),
                At {
                    x: PAD + GUTTER + index as f64 * (CARD_W + GAP_X),
                    y: (height - used) / 2.0 + row as f64 * (CARD_H + GAP_Y),
                    column: index,
                },
            );
        }
    }
    let width = PAD * 2.0
        + GUTTER
        + if columns[1].is_empty() {
            CARD_W
        } else {
            2.0 * CARD_W + GAP_X
        };
    (position, width, height)
}

/// One reference: a variable of `from` that reads `output` of `to`.
struct Edge<'a> {
    from: &'a str,
    to: &'a str,
    variable: &'a str,
    output: &'a str,
}

/// Every reference of the plan, in the plan's order.
fn references_of(plan: &LocalPlan) -> Vec<Edge<'_>> {
    plan.services
        .iter()
        .flat_map(|s| {
            s.refs.iter().map(move |r| Edge {
                from: &s.name,
                to: &r.target,
                variable: &r.variable,
                output: &r.output,
            })
        })
        .collect()
}

/// The arrows: one per pair of resources, however many variables connect them, each from its own point on a
/// card's edge.
fn edge_paths(references: &[Edge], position: &HashMap<String, At>) -> String {
    // One line per pair of resources, however many variables connect them (in the order first seen).
    let mut pairs: Vec<(String, String, Vec<String>)> = Vec::new();
    for reference in references {
        if !position.contains_key(reference.from) || !position.contains_key(reference.to) {
            continue;
        }
        let label = format!(
            "{}.{} → {}.{}",
            reference.from, reference.variable, reference.to, reference.output
        );
        match pairs
            .iter_mut()
            .find(|(f, t, _)| f == reference.from && t == reference.to)
        {
            Some((_, _, labels)) => labels.push(label),
            None => pairs.push((
                reference.from.to_string(),
                reference.to.to_string(),
                vec![label],
            )),
        }
    }
    // Each line gets its own point on a card's edge, ordered by where the other end sits.
    let mut ports: HashMap<String, Vec<String>> = HashMap::new();
    let mut port = |card: &str, side: &str, other: &str| {
        let list = ports.entry(format!("{card}:{side}")).or_default();
        if !list.iter().any(|o| o == other) {
            list.push(other.to_string());
        }
    };
    for (from, to, _) in &pairs {
        let same_column = position[from].column == position[to].column;
        port(from, if same_column { "left" } else { "right" }, to);
        port(to, "left", from);
    }
    let anchor = |card: &str, side: &str, other: &str| -> f64 {
        let mut list: Vec<String> = ports
            .get(&format!("{card}:{side}"))
            .cloned()
            .unwrap_or_else(|| vec![other.to_string()]);
        list.sort_by(|a, b| {
            position[a]
                .y
                .partial_cmp(&position[b].y)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let step = CARD_H / (list.len() as f64 + 1.0);
        let at = list
            .iter()
            .position(|o| o == other)
            .map_or(-1.0, |i| i as f64);
        position[card].y + step * (at + 1.0)
    };
    let paths: Vec<String> = pairs
        .iter()
        .map(|(from, to, labels)| {
            let (a, b) = (position[from], position[to]);
            let d = if a.column == b.column {
                let (y1, y2) = (anchor(from, "left", to), anchor(to, "left", from));
                let reach = (GUTTER - 10.0).min(24.0 + (y2 - y1).abs() / 8.0);
                format!(
                    "M {} {} C {} {}, {} {}, {} {}",
                    number_string(a.x),
                    number_string(y1),
                    number_string(a.x - reach),
                    number_string(y1),
                    number_string(b.x - reach),
                    number_string(y2),
                    number_string(b.x - 2.0),
                    number_string(y2)
                )
            } else {
                let (y1, y2) = (anchor(from, "right", to), anchor(to, "left", from));
                let x1 = a.x + CARD_W;
                let bend = (b.x - x1) / 2.0;
                format!(
                    "M {} {} C {} {}, {} {}, {} {}",
                    number_string(x1),
                    number_string(y1),
                    number_string(x1 + bend),
                    number_string(y1),
                    number_string(b.x - bend),
                    number_string(y2),
                    number_string(b.x - 2.0),
                    number_string(y2)
                )
            };
            format!(
                "<path d=\"{d}\" marker-end=\"url(#arrow)\"><title>{}</title></path>",
                labels.iter().map(|l| esc(l)).collect::<Vec<_>>().join("\n")
            )
        })
        .collect();
    paths.join("\n      ")
}

/// The cards, each placed where [`lay_out`] put it.
fn cards_html(cards: &[Card], position: &HashMap<String, At>) -> String {
    cards
        .iter()
        .map(|card| {
            let at = position[&card.id];
            let address = match (&card.address, &card.href) {
                (Some(address), Some(href)) => format!("<a class=\"addr\" href=\"{}\">{}</a>", esc(href), esc(address)),
                (Some(address), None) => format!("<span class=\"addr\">{}</span>", esc(address)),
                (None, _) => "<span class=\"addr none\">private network only</span>".to_string(),
            };
            format!(
                "<article class=\"card {}\" style=\"left:{}px;top:{}px\">\n        <header><span class=\"name\">{}</span><span class=\"kind\">{}</span></header>\n        <p>{}</p>\n        {}\n      </article>",
                esc(card.kind.split(' ').next().unwrap_or("")),
                number_string(at.x),
                number_string(at.y),
                esc(&card.name),
                esc(&card.kind),
                card.lines.iter().map(|l| esc(l)).collect::<Vec<_>>().join("<br>"),
                address
            )
        })
        .collect::<Vec<_>>()
        .join("\n      ")
}

/// The table of references under the canvas.
fn reference_rows(references: &[Edge]) -> String {
    references
        .iter()
        .map(|e| {
            format!(
                "<tr><td><b>{}</b>.{}</td><td class=\"arrow\">→</td><td><b>{}</b>.{}</td></tr>",
                esc(e.from),
                esc(e.variable),
                esc(e.to),
                esc(e.output)
            )
        })
        .collect::<Vec<_>>()
        .join("\n        ")
}
