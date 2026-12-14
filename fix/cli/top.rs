use crate::{Client, Result};
use common::protocol::control::{
    ActiveEvaluation, EvaluationMemory, EvaluationOperation, EvaluationState, MachineProgress,
    RemoteAvailability, RuntimeStats, TopSnapshot,
};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Cell, Clear, Paragraph, Row, Table, TableState, Wrap},
};
use std::{
    io::{self, IsTerminal},
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_secs(2);

fn task_name(task: &common::protocol::control::EvaluationTask) -> String {
    let full = hex::encode(task.id);
    if !common::progress::abbreviating() {
        return full;
    }
    let name = common::progress::display_task_name(task);
    if name != full {
        return name;
    }
    let Ok(handle) = fixhandle::Handle::parse_ref(&task.id) else {
        return name;
    };
    let byte_len = handle.byte_len();
    match handle.name() {
        fixhandle::Name::Machine { index, storage_id } => {
            format!(
                "m{storage_id}.{index}:{byte_len}:{:02x}{:02x}",
                task.id[30], task.id[31]
            )
        }
        fixhandle::Name::Local { address } => {
            format!(
                "l{address:x}:{byte_len}:{:02x}{:02x}",
                task.id[30], task.id[31]
            )
        }
        _ => name,
    }
}

fn location(path: &[String]) -> String {
    if path.is_empty() {
        "local".into()
    } else {
        path.join("!").chars().filter(|c| !c.is_control()).collect()
    }
}

fn memory(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.1}G", bytes as f64 / (1u64 << 30) as f64)
    } else if bytes >= 1 << 20 {
        format!("{:.1}M", bytes as f64 / (1u64 << 20) as f64)
    } else if bytes >= 1 << 10 {
        format!("{:.1}K", bytes as f64 / 1024.)
    } else {
        format!("{bytes}B")
    }
}

fn cpu(
    now: &RuntimeStats,
    before: Option<&RuntimeStats>,
    field: fn(&RuntimeStats) -> Option<u64>,
) -> Option<f64> {
    let old = before?;
    let elapsed = now.elapsed_ns.checked_sub(old.elapsed_ns)?;
    let busy = field(now)?.checked_sub(field(old)?)?;
    (elapsed > 0).then(|| busy as f64 / elapsed as f64)
}

fn meter(parts: [f64; 3], capacity: f64, label: String, width: usize) -> Cell<'static> {
    if capacity <= 0. {
        return Cell::from(label);
    }
    let mut spans = Vec::new();
    let mut end = 0;
    let mut sum = 0.;
    for (amount, color) in parts
        .into_iter()
        .zip([Color::Green, Color::Yellow, Color::Red])
    {
        sum += amount;
        let next = ((sum / capacity).clamp(0., 1.) * width as f64).round() as usize;
        spans.push(Span::styled(
            "▮".repeat(next - end),
            Style::default().fg(color),
        ));
        end = next;
    }
    spans.push(Span::styled(
        "·".repeat(width - end),
        Style::default().fg(Color::DarkGray),
    ));
    spans.push(Span::raw(format!(" {label}")));
    Cell::from(Line::from(spans))
}

fn node_row(node: &MachineProgress, previous: &TopSnapshot, bar_width: usize) -> Row<'static> {
    let name = location(&node.location);
    let Some(now) = node.runtime.as_ref() else {
        let state = match &node.availability {
            Some(RemoteAvailability::Unavailable(reason)) => format!(
                "unavailable ({})",
                reason
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect::<String>()
            ),
            Some(RemoteAvailability::Available { .. }) => "available".into(),
            Some(RemoteAvailability::Connecting) => "connecting".into(),
            _ => "configured".into(),
        };
        return Row::new([name, state]);
    };
    let old = previous
        .machines
        .iter()
        .find(|n| n.node == node.node && n.location == node.location)
        .and_then(|n| n.runtime.as_ref());
    let cpu = cpu(now, old, |s| s.cpu_ns).map_or_else(
        || Cell::from("–"),
        |total| {
            let system = cpu(now, old, |s| s.system_cpu_ns)
                .unwrap_or_default()
                .min(total);
            meter(
                [total - system, 0., system],
                now.workers.max(1) as f64,
                format!("{:.0}%", total * 100.),
                bar_width,
            )
        },
    );
    let ram = meter(
        [
            now.memory_reserved_used as f64,
            now.memory_reserved.saturating_sub(now.memory_reserved_used) as f64,
            now.memory_unreserved_used as f64,
        ],
        now.memory_total as f64,
        format!("{}/{}", memory(now.memory_used), memory(now.memory_total)),
        bar_width,
    );
    Row::new(vec![
        Cell::from(name),
        Cell::from(format!("{}/{}", now.busy_workers, now.workers)),
        cpu,
        ram,
        Cell::from(now.queued.to_string()),
    ])
}

#[derive(Clone, Copy, Default)]
enum Visibility {
    #[default]
    Show,
    Dim,
    Hide,
}

impl Visibility {
    fn next(self) -> Self {
        match self {
            Self::Show => Self::Dim,
            Self::Dim => Self::Hide,
            Self::Hide => Self::Show,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Show => "show",
            Self::Dim => "dim",
            Self::Hide => "hide",
        }
    }
}

fn task_order(tasks: &[ActiveEvaluation], view: &View) -> Vec<usize> {
    let mut rows: Vec<_> = (0..tasks.len())
        .filter(|&i| view.visible(&tasks[i]))
        .collect();
    rows.sort_by_key(|&i| {
        let row = &tasks[i];
        let priority = match (row.state, row.task.operation) {
            (EvaluationState::Running, Some(EvaluationOperation::Apply))
                if matches!(row.memory, Some(EvaluationMemory::Admitted { .. })) =>
            {
                0
            }
            (EvaluationState::Running, Some(EvaluationOperation::Load))
                if row.task.transfer.is_some() =>
            {
                0
            }
            (EvaluationState::Running, _) => 1,
            (EvaluationState::Pending, _) => 2,
            (EvaluationState::Blocked, _) => 3,
        };
        (priority, std::cmp::Reverse(row.elapsed_ns))
    });
    rows
}

fn task_fields(work: &ActiveEvaluation, machines: &[MachineProgress]) -> [String; 9] {
    let task = &work.task;
    let mut name = common::progress::display_task_title(task);
    if let Some(peer) = task.transfer_peer
        && let Some((source, destination)) = &task.transfer
        && source != destination
    {
        let (direction, endpoint) = if source.is_empty() {
            ("to", destination)
        } else {
            ("from", source)
        };
        let other = machines
            .iter()
            .find(|machine| machine.node == Some(peer))
            .map_or_else(
                || location(&[work.location.as_slice(), endpoint].concat()),
                |machine| location(&machine.location),
            );
        if !name.is_empty() {
            name.push(' ');
        }
        name.push_str(&format!("{direction} {other}"));
    }
    if let Some(bytes) = task.transfer_size {
        name.push_str(&format!(" ({})", memory(bytes)));
    }
    if work.parents.len() > 1 {
        name.push_str(&format!(" ({} parents)", work.parents.len()));
    }
    let state = match work.state {
        EvaluationState::Pending => "○",
        EvaluationState::Running => "●",
        EvaluationState::Blocked => "⧖",
    };
    let fix_name = task_name(task);
    if task.operation == Some(EvaluationOperation::Schedule) && fix_name != task.name {
        name = "scheduler".into();
    }
    let progress = work
        .progress
        .and_then(|(done, total)| (100 * u128::from(done)).checked_div(u128::from(total)))
        .map_or_else(String::new, |percent| percent.to_string());
    let operation = match task.operation {
        Some(EvaluationOperation::Evaluate) => "E",
        Some(EvaluationOperation::Apply) => "A",
        Some(EvaluationOperation::Load) => "L",
        Some(EvaluationOperation::Think) => "T",
        Some(EvaluationOperation::Force) => "F",
        Some(EvaluationOperation::Select) => "S",
        Some(EvaluationOperation::Schedule) | None => "",
    };
    let (used, reserved) = match &work.memory {
        Some(EvaluationMemory::Admitted { used, reserved }) => (memory(*used), memory(*reserved)),
        Some(EvaluationMemory::Pending { requested }) => (memory(0), memory(*requested)),
        None if task.operation == Some(EvaluationOperation::Schedule) => {
            ("–".into(), String::new())
        }
        None => ("–".into(), "–".into()),
    };
    let time = if task.operation.is_some() {
        format!("{:.1}s", work.elapsed_ns as f64 / 1e9)
    } else {
        String::new()
    };
    [
        state.into(),
        location(&work.location),
        time,
        used,
        reserved,
        operation.into(),
        fix_name,
        progress,
        name,
    ]
}

#[derive(Default)]
struct View {
    anonymous: Visibility,
    pending: Visibility,
    blocked: Visibility,
    horizontal: u16,
    detail: Option<ActiveEvaluation>,
    detail_scroll: u16,
    nodes_focused: bool,
    nodes: TableState,
    tasks: TableState,
}

impl View {
    fn visible(&self, task: &ActiveEvaluation) -> bool {
        !(task.anonymous && matches!(self.anonymous, Visibility::Hide)
            || task.state == EvaluationState::Pending && matches!(self.pending, Visibility::Hide)
            || task.state == EvaluationState::Blocked && matches!(self.blocked, Visibility::Hide))
    }

    fn dimmed(&self, task: &ActiveEvaluation) -> bool {
        task.anonymous && matches!(self.anonymous, Visibility::Dim)
            || task.state == EvaluationState::Pending && matches!(self.pending, Visibility::Dim)
            || task.state == EvaluationState::Blocked && matches!(self.blocked, Visibility::Dim)
    }

    fn open_detail(&mut self, snapshot: &TopSnapshot) {
        let order = task_order(&snapshot.tasks, self);
        if let Some(&index) = self.tasks.selected().and_then(|row| order.get(row)) {
            self.detail = Some(snapshot.tasks[index].clone());
            self.detail_scroll = 0;
        }
    }

    fn draw_detail(&mut self, frame: &mut Frame, current: &TopSnapshot) {
        let Some(task) = self.detail.as_mut() else {
            return;
        };
        let latest = current.tasks.iter().find(|r| {
            r.node == task.node
                && r.task.operation == task.task.operation
                && r.task.id == task.task.id
        });
        let status = match latest {
            Some(row) => {
                task.clone_from(row);
                match row.state {
                    EvaluationState::Running => "running",
                    EvaluationState::Pending => "pending",
                    EvaluationState::Blocked => "blocked",
                }
            }
            None => "no longer listed",
        };
        let mut fields = Vec::new();
        let mut field = |label: &'static str, value: String| fields.push((label, value));
        if let Some(op) = task.task.operation {
            field("Operation", op.to_string());
        }
        let display_name = task_name(&task.task);
        let handle = hex::encode(task.task.id);
        let abbreviated = display_name != handle;
        field("Name", display_name);
        if abbreviated {
            field("Full handle", handle);
        }
        if let Some((id, label)) = &task.task.callable {
            let handle = hex::encode(id);
            if label.is_empty() {
                field("Callable", handle);
            } else {
                field(
                    "Callable",
                    label.chars().filter(|c| !c.is_control()).collect(),
                );
                field("Callable handle", handle);
            }
        }
        if !task.task.title.is_empty() {
            field(
                "Title",
                task.task
                    .title
                    .chars()
                    .filter(|c| *c == '\n' || !c.is_control())
                    .collect(),
            );
        }
        field("Node", location(&task.location));
        field("Status", status.into());
        if task.task.operation.is_some() {
            field("Elapsed", format!("{:.3}s", task.elapsed_ns as f64 / 1e9));
        }
        match &task.memory {
            Some(EvaluationMemory::Admitted { used, reserved }) => {
                field("Used", format!("{used} bytes"));
                field("Reserved", format!("{reserved} bytes"));
            }
            Some(EvaluationMemory::Pending { requested }) => {
                field("Requested", format!("{requested} bytes"));
                field("Reserved", "0 bytes".into());
            }
            None => (),
        }
        if let Some((done, total)) = task.progress {
            field("Progress", format!("{done}/{total}"));
        }
        if let Some((source, destination)) = &task.task.transfer {
            field(
                "Transfer",
                format!("{} → {}", location(source), location(destination)),
            );
        }
        if let Some(bytes) = task.task.transfer_size {
            field("Size", format!("{bytes} bytes"));
        }
        for parent in &task.parents {
            field(
                "Parent",
                format!(
                    "{} {} on {}",
                    parent.operation,
                    hex::encode(parent.id),
                    hex::encode(parent.node)
                ),
            );
        }
        let block = Block::bordered()
            .title(" Task details ")
            .title_bottom(" ↑↓ scroll   Enter/Esc back ");
        let area = frame.area();
        let body = block.inner(area);
        let gutter = fields
            .iter()
            .map(|(label, _)| label.len() as u16 + 2)
            .max()
            .unwrap_or(0)
            .min(body.width / 2);
        let width = body.width - gutter;
        let fields: Vec<_> = fields
            .into_iter()
            .map(|(label, text)| {
                let content = Paragraph::new(text).wrap(Wrap { trim: false });
                let height = content.line_count(width).max(1);
                (label, content, height)
            })
            .collect();
        let total: usize = fields.iter().map(|(_, _, height)| *height).sum();
        self.detail_scroll = self.detail_scroll.min(
            total
                .saturating_sub(body.height as usize)
                .min(u16::MAX as usize) as u16,
        );
        frame.render_widget(Clear, area);
        frame.render_widget(block, area);
        let mut skip = self.detail_scroll as usize;
        let mut y = body.y;
        for (label, content, height) in fields {
            if y >= body.bottom() {
                break;
            }
            if skip >= height {
                skip -= height;
                continue;
            }
            let shown = (height - skip).min((body.bottom() - y) as usize) as u16;
            if skip == 0 {
                frame.render_widget(
                    Span::styled(label, Style::default().fg(Color::Cyan)),
                    Rect::new(body.x, y, gutter, 1),
                );
            }
            frame.render_widget(
                content.scroll((skip as u16, 0)),
                Rect::new(body.x + gutter, y, width, shown),
            );
            y += shown;
            skip = 0;
        }
    }

    fn scroll(&mut self, by: isize, snapshot: &TopSnapshot) {
        let len = if self.nodes_focused {
            snapshot.machines.len()
        } else {
            task_order(&snapshot.tasks, self).len()
        };
        let state = if self.nodes_focused {
            &mut self.nodes
        } else {
            &mut self.tasks
        };
        state.select((len > 0).then(|| {
            state
                .selected()
                .unwrap_or(0)
                .saturating_add_signed(by)
                .min(len - 1)
        }));
    }
    fn draw(&mut self, frame: &mut Frame, current: &TopSnapshot, previous: &TopSnapshot) {
        if self.detail.is_some() {
            self.draw_detail(frame, current);
            return;
        }
        let node_height = (current.machines.len().min(u16::MAX as usize - 3) as u16 + 3)
            .min(frame.area().height / 2);
        let [nodes, tasks, keys] = Layout::vertical([
            Constraint::Length(node_height),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        let header = Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD);
        let selection = Style::default().add_modifier(Modifier::REVERSED);
        let bar = if frame.area().width >= 100 { 16 } else { 10 };
        let queue_width = current
            .machines
            .iter()
            .filter_map(|node| node.runtime.as_ref())
            .map(|stats| stats.queued.checked_ilog10().unwrap_or(0) as u16 + 1)
            .max()
            .unwrap_or(1);
        let table = Table::new(
            current.machines.iter().map(|m| node_row(m, previous, bar)),
            [
                Constraint::Fill(1),
                Constraint::Length(7),
                Constraint::Length(bar as u16 + 7),
                Constraint::Length(bar as u16 + 15),
                Constraint::Length(queue_width),
            ],
        )
        .header(Row::new(["NODE", "WORKERS", "CPU", "RAM", "Q"]).style(header))
        .block(Block::bordered().title(" Fix cluster "))
        .row_highlight_style(selection);
        frame.render_stateful_widget(table, nodes, &mut self.nodes);
        let visible = task_order(&current.tasks, self);
        let block = Block::bordered().title(format!(" Work · {} ", visible.len()));
        let area = block.inner(tasks);
        frame.render_widget(block, tasks);
        let headings =
            ["", "NODE", "TIME", "MEM", "REQ", "OP", "NAME", "%", "TITLE"].map(str::to_owned);
        let mut widths = headings
            .each_ref()
            .map(|field| Line::raw(field.as_str()).width());
        widths[0] = 1;

        if !common::progress::abbreviating() {
            widths[6] = 64;
        }
        let fields: Vec<_> = visible
            .iter()
            .map(|&i| {
                let row = task_fields(&current.tasks[i], &current.machines);
                for (width, field) in widths.iter_mut().zip(&row) {
                    *width = (*width).max(Line::raw(field.as_str()).width());
                }
                row
            })
            .collect();
        let total = widths.iter().sum::<usize>() + widths.len() - 1;
        self.horizontal = self.horizontal.min(
            total
                .saturating_sub(area.width as usize)
                .min(u16::MAX as usize) as u16,
        );
        let line = |row: &[String; 9]| {
            let mut text = String::new();
            for (i, field) in row.iter().enumerate() {
                text.push_str(field);
                if i + 1 < row.len() {
                    text.extend(std::iter::repeat_n(
                        ' ',
                        1 + widths[i] - Line::raw(field.as_str()).width(),
                    ));
                }
            }
            Line::raw(text)
        };
        let height = usize::from(area.height.saturating_sub(1));
        let selected = self.tasks.selected();
        let mut offset = self.tasks.offset().min(fields.len().saturating_sub(height));
        if let Some(i) = selected {
            offset = offset.min(i).max((i + 1).saturating_sub(height));
        }
        *self.tasks.offset_mut() = offset;
        let mut lines = vec![line(&headings).style(header)];
        for (i, row) in fields.iter().enumerate().skip(offset).take(height) {
            let mut style = Style::default();
            if self.dimmed(&current.tasks[visible[i]]) {
                style = style.add_modifier(Modifier::DIM);
            }
            if selected == Some(i) {
                style = style.patch(selection);
            }
            lines.push(line(row).style(style));
        }
        frame.render_widget(Paragraph::new(lines).scroll((0, self.horizontal)), area);
        let footer = format!(
            "● running ○ pending ⧖ blocked  a anonymous {}  p pending {}  b blocked {}  Enter details  q quit",
            self.anonymous.label(),
            self.pending.label(),
            self.blocked.label()
        );
        frame.render_widget(Paragraph::new(footer), keys);
    }
}

pub fn run(mut client: Client) -> Result<u8> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("fix top requires an interactive terminal".into());
    }
    let mut current = client.status()?;
    let mut previous = TopSnapshot::default();
    let mut terminal = ratatui::try_init()?;
    let result = (|| -> Result<()> {
        let mut view = View::default();
        let mut deadline = Instant::now() + INTERVAL;
        loop {
            view.scroll(0, &current);
            terminal.draw(|frame| view.draw(frame, &current, &previous))?;
            if event::poll(deadline.saturating_duration_since(Instant::now()))?
                && let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                match key.code {
                    KeyCode::Enter | KeyCode::Esc if view.detail.is_some() => view.detail = None,
                    KeyCode::Home if view.detail.is_some() => view.detail_scroll = 0,
                    KeyCode::End if view.detail.is_some() => view.detail_scroll = u16::MAX,
                    KeyCode::Down | KeyCode::PageDown if view.detail.is_some() => {
                        view.detail_scroll = view
                            .detail_scroll
                            .saturating_add(if key.code == KeyCode::Down { 1 } else { 10 })
                    }
                    KeyCode::Up | KeyCode::PageUp if view.detail.is_some() => {
                        view.detail_scroll = view
                            .detail_scroll
                            .saturating_sub(if key.code == KeyCode::Up { 1 } else { 10 })
                    }
                    KeyCode::Char('q') | KeyCode::Esc => break,
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break,
                    _ if view.detail.is_some() => (),
                    KeyCode::Enter if !view.nodes_focused => view.open_detail(&current),
                    KeyCode::Left => view.horizontal = view.horizontal.saturating_sub(8),
                    KeyCode::Right => view.horizontal = view.horizontal.saturating_add(8),
                    KeyCode::Char('a') => {
                        view.anonymous = view.anonymous.next();
                        view.tasks.select(Some(0));
                    }
                    KeyCode::Char('p') => {
                        view.pending = view.pending.next();
                        view.tasks.select(Some(0));
                    }
                    KeyCode::Char('b') => {
                        view.blocked = view.blocked.next();
                        view.tasks.select(Some(0));
                    }
                    KeyCode::Tab => {
                        if view.nodes_focused {
                            view.nodes.select(None)
                        } else {
                            view.tasks.select(None)
                        }
                        view.nodes_focused = !view.nodes_focused;
                    }
                    KeyCode::Home => view.scroll(isize::MIN, &current),
                    KeyCode::End => view.scroll(isize::MAX, &current),
                    KeyCode::Down => view.scroll(1, &current),
                    KeyCode::Up => view.scroll(-1, &current),
                    KeyCode::PageDown => view.scroll(10, &current),
                    KeyCode::PageUp => view.scroll(-10, &current),
                    _ => {}
                }
            }
            if Instant::now() >= deadline {
                previous = std::mem::replace(&mut current, client.status()?);
                deadline = Instant::now() + INTERVAL;
            }
        }
        Ok(())
    })();
    ratatui::try_restore()?;
    result?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::protocol::control::EvaluationTask;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn load_titles_describe_todos_and_identify_the_other_node() {
        let mut load = ActiveEvaluation {
            node: [1; 16],
            task: EvaluationTask {
                operation: Some(EvaluationOperation::Load),
                title: "Todo: file:///sources/archive.tar".into(),
                transfer: Some((Vec::new(), Vec::new())),
                transfer_size: Some(4096),
                ..EvaluationTask::default()
            },
            location: Vec::new(),
            elapsed_ns: 0,
            state: EvaluationState::Running,
            parents: Vec::new(),
            anonymous: false,
            progress: None,
            memory: None,
        };
        let nodes = [
            MachineProgress {
                node: Some([1; 16]),
                ..MachineProgress::default()
            },
            MachineProgress {
                node: Some([2; 16]),
                location: vec!["worker".into()],
                ..MachineProgress::default()
            },
        ];
        assert_eq!(
            task_fields(&load, &nodes)[8],
            "Todo: file:///sources/archive.tar (4.0K)"
        );

        load.task.title.clear();
        load.task.transfer_peer = Some([2; 16]);
        load.task.transfer = Some((vec!["alternate-alias".into()], Vec::new()));
        assert_eq!(task_fields(&load, &nodes)[8], "from worker (4.0K)");
        assert_eq!(task_fields(&load, &[])[8], "from alternate-alias (4.0K)");

        load.task.transfer = Some((Vec::new(), vec!["alternate-alias".into()]));
        assert_eq!(task_fields(&load, &nodes)[8], "to worker (4.0K)");
    }

    #[test]
    fn task_details_align_explicit_and_wrapped_title_lines() {
        let task = ActiveEvaluation {
            node: [0; 16],
            task: EvaluationTask {
                name: "input".into(),
                title: "first line\nsecond line followed by enough words to wrap".into(),
                operation: Some(EvaluationOperation::Apply),
                ..EvaluationTask::default()
            },
            location: Vec::new(),
            elapsed_ns: 0,
            state: EvaluationState::Running,
            parents: Vec::new(),
            anonymous: false,
            progress: Some((1, 2)),
            memory: Some(EvaluationMemory::Admitted {
                used: 4096,
                reserved: 65536,
            }),
        };
        let mut queued = task.clone();
        queued.state = EvaluationState::Pending;
        queued.task.id = [1; 32];
        queued.progress = None;
        queued.memory = Some(EvaluationMemory::Pending { requested: 1 << 20 });
        let mut blocked = task.clone();
        blocked.state = EvaluationState::Blocked;
        blocked.task.id = [2; 32];
        blocked.anonymous = true;
        let snapshot = TopSnapshot {
            tasks: vec![task, queued, blocked],
            ..TopSnapshot::default()
        };
        let mut view = View::default();
        view.scroll(0, &snapshot);
        let mut list = Terminal::new(TestBackend::new(150, 16)).unwrap();
        list.draw(|frame| view.draw(frame, &snapshot, &snapshot))
            .unwrap();
        let rows: Vec<String> = list
            .backend()
            .buffer()
            .content
            .chunks(150)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        let running = rows.iter().find(|row| row.contains("● local")).unwrap();
        assert!(running.contains("4.0K") && running.contains("64.0K") && running.contains("50"));
        let pending = rows.iter().find(|row| row.contains("○ local")).unwrap();
        assert!(pending.contains("0B") && pending.contains("1.0M"));
        assert!(rows.iter().any(|row| row.contains("⧖ local")));
        view.anonymous = Visibility::Hide;
        assert_eq!(task_order(&snapshot.tasks, &view).len(), 2);
        view.pending = Visibility::Hide;
        assert_eq!(task_order(&snapshot.tasks, &view).len(), 1);
        view.anonymous = Visibility::Show;
        view.blocked = Visibility::Dim;
        assert!(view.dimmed(&snapshot.tasks[2]));
        view.blocked = Visibility::Hide;
        assert_eq!(task_order(&snapshot.tasks, &view).len(), 1);
        view.open_detail(&snapshot);
        let mut terminal = Terminal::new(TestBackend::new(36, 24)).unwrap();
        terminal
            .draw(|frame| view.draw(frame, &snapshot, &snapshot))
            .unwrap();
        let rows: Vec<String> = terminal
            .backend()
            .buffer()
            .content
            .chunks(36)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect();
        let first = rows
            .iter()
            .position(|row| row.contains("first line"))
            .unwrap();
        let column = rows[first].find("first line").unwrap();
        assert_eq!(rows[first + 1].find("second line"), Some(column));
        let wrapped = &rows[first + 2];
        assert_eq!(wrapped[..column], rows[first + 1][..column]);
        assert!(wrapped[column..].chars().next().unwrap().is_alphabetic());
        assert!(rows.iter().any(|row| row.contains("1/2")));
        assert!(rows.iter().any(|row| row.contains("4096 bytes")));
        assert!(rows.iter().any(|row| row.contains("65536 bytes")));
    }
}
