use std::borrow::Cow;

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Flex, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Cell, HighlightSpacing, Padding, Paragraph, Row, Table, TableState,
};

use crate::picker::{Item, ListRow, Mode, NEW_AGENTS, NewAgentPrompt, Picker, Prompt, Target};
use crate::triage::{Attention, Display, Section};

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const HIGHLIGHT: &str = "▎ ";
/// Blank cells after Workspace and Agent, so the last three columns read apart.
const GAP: u16 = 1;
/// The fewest title cells worth showing beside ` (focused)` or quoting in a prompt.
const MIN_LABEL: usize = 8;
/// Thread cells kept before Status, Workspace and Agent give up theirs.
const MIN_THREAD: u16 = 24;
/// The most Thread cells Status gives up from the room it keeps for rows not on show.
const WIDE_THREAD: u16 = 40;
const FOCUSED: &str = " (focused)";

/// List rows kept on screen before the screen preview gives up its own.
const MIN_LIST: u16 = 8;
/// The smallest preview worth drawing: its heading, three screen rows and its closing rule.
const MIN_PREVIEW: u16 = 5;
/// Rows of everything but the list and the preview.
const CHROME: u16 = 8;

/// What the preview below the list shows of the selected thread.
pub enum Preview<'a> {
    Screen(&'a str),
    Note(&'static str),
    Failed(&'a str),
}

pub fn draw(
    frame: &mut Frame,
    picker: &mut Picker,
    tick: usize,
    pin_icon: &str,
    preview: &Preview,
) {
    let area = frame.area().inner(Margin::new(1, 0));
    let rows = picker.rows();
    let preview_rows = preview_height(area.height.saturating_sub(CHROME));
    let [
        search,
        _,
        heading,
        top_rule,
        list,
        bottom_rule,
        preview_area,
        footer,
    ] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(preview_rows),
        Constraint::Length(1),
    ])
    .areas(area);

    draw_search(frame, picker, search);
    draw_preview(frame, picker.selected(), preview, preview_area);

    let shown: Vec<&Item> = rows
        .iter()
        .filter_map(|row| match row {
            ListRow::Agent(item) => Some(*item),
            ListRow::Section { .. } => None,
        })
        .collect();
    let columns = Columns::new(picker.items(), &shown, area.width, pin_icon);
    draw_heading(frame, picker, &columns, heading);

    let (above, below) = if rows.is_empty() {
        draw_empty(frame, picker, list);
        (0, 0)
    } else {
        let numbered = picker.mode() == Mode::Navigate;
        let offset = first_row_on_screen(picker.offset(), picker.selected_row(), list.height);
        let mut agents_on_screen = 0;
        let table_rows: Vec<Row> = rows
            .iter()
            .enumerate()
            .map(|(i, list_row)| match list_row {
                ListRow::Agent(item) => {
                    let number = (numbered && i >= offset).then(|| {
                        agents_on_screen += 1;
                        agents_on_screen
                    });
                    row(item, number, tick, pin_icon, &columns)
                }
                ListRow::Section {
                    section,
                    count,
                    open,
                } => section_row(*section, *count, *open),
            })
            .collect();
        let table = Table::new(table_rows, columns.constraints)
            .highlight_symbol(Line::from(HIGHLIGHT).blue())
            .highlight_spacing(HighlightSpacing::Always)
            .row_highlight_style(
                Style::new()
                    .bg(Color::DarkGray)
                    .remove_modifier(Modifier::DIM),
            )
            .column_spacing(1);
        let mut state = TableState::default()
            .with_offset(offset)
            .with_selected(picker.selected_row());
        frame.render_stateful_widget(table, list, &mut state);
        let (offset, height) = (state.offset(), usize::from(list.height));
        let hidden = (
            threads(&rows[..offset.min(rows.len())]),
            threads(rows.get(offset + height..).unwrap_or_default()),
        );
        picker.set_viewport(offset, height);
        hidden
    };
    frame.render_widget(Paragraph::new(rule(top_rule.width, '↑', above)), top_rule);
    frame.render_widget(
        Paragraph::new(rule(bottom_rule.width, '↓', below)),
        bottom_rule,
    );

    let (line, cursor) = footer_line(picker, usize::from(footer.width));
    frame.render_widget(Paragraph::new(line), footer);
    if let Some(column) = cursor {
        let x = footer
            .x
            .saturating_add(u16::try_from(column).unwrap_or(u16::MAX))
            .min(footer.right().saturating_sub(1));
        frame.set_cursor_position((x, footer.y));
    }
}

/// The preview's share of `room`, the rows the list and preview split: half, leaving the list at
/// least [`MIN_LIST`], or none when that leaves too little. It depends only on the room, so the
/// layout holds still as threads come and go.
fn preview_height(room: u16) -> u16 {
    if room < MIN_LIST + MIN_PREVIEW {
        return 0;
    }
    room - (room / 2).max(MIN_LIST)
}

fn draw_preview(frame: &mut Frame, selected: Option<&Item>, preview: &Preview, area: Rect) {
    if area.height == 0 {
        return;
    }
    let [heading, body, closing] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(area);
    let width = usize::from(area.width);
    let title = match selected {
        Some(item) => format!("screen · {}", item.row.label()),
        None => "screen".to_owned(),
    };
    frame.render_widget(
        Paragraph::new(Line::from(ellipsize(&title, width).into_owned()).dim()),
        heading,
    );
    let shown = match preview {
        Preview::Screen(text) => {
            let lines: Vec<&str> = text.lines().collect();
            let from = lines.len().saturating_sub(usize::from(body.height));
            let lines = lines[from..]
                .iter()
                .map(|line| Line::from(line.replace('\t', "    ")));
            Paragraph::new(lines.collect::<Vec<_>>())
        }
        Preview::Note(note) => Paragraph::new(Line::from(*note).dim()),
        Preview::Failed(error) => Paragraph::new(
            Line::from(ellipsize(&format!("can't read its screen: {error}"), width).into_owned())
                .red(),
        ),
    };
    frame.render_widget(shown, body);
    frame.render_widget(Paragraph::new(rule(closing.width, '↓', 0)), closing);
}

fn draw_heading(frame: &mut Frame, picker: &Picker, columns: &Columns, area: Rect) {
    let number_heading = if picker.mode() == Mode::Search {
        ""
    } else {
        "#"
    };
    let header = Table::new(Vec::<Row>::new(), columns.constraints)
        .header(
            Row::new([
                number_heading,
                "",
                "",
                "Thread",
                "Workspace",
                "Agent",
                "Status",
            ])
            .dim(),
        )
        .highlight_symbol(HIGHLIGHT)
        .highlight_spacing(HighlightSpacing::Always)
        .column_spacing(1);
    frame.render_widget(header, area);
}

/// Threads in `rows`, counting those inside collapsed sections.
fn threads(rows: &[ListRow]) -> usize {
    rows.iter()
        .map(|row| match row {
            ListRow::Agent(_) => 1,
            ListRow::Section {
                count, open: false, ..
            } => *count,
            ListRow::Section { .. } => 0,
        })
        .sum()
}

/// A divider that says how many threads sit beyond it, when any do.
fn rule(width: u16, arrow: char, hidden: usize) -> Line<'static> {
    let width = usize::from(width);
    if hidden == 0 {
        return Line::from("─".repeat(width)).dark_gray();
    }
    let label = format!(" {arrow} {hidden} more ");
    let tail = 2;
    let lead = width.saturating_sub(cells(&label) + tail);
    Line::from(vec![
        Span::from("─".repeat(lead)).dark_gray(),
        Span::from(label).dim(),
        Span::from("─".repeat(tail)).dark_gray(),
    ])
}

fn draw_search(frame: &mut Frame, picker: &Picker, area: Rect) {
    let searching = picker.mode() == Mode::Search;
    let border = if searching {
        Style::new().cyan()
    } else {
        Style::new().dark_gray()
    };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(border)
        .padding(Padding::horizontal(1));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let count = if picker.filter().is_empty() {
        picker.total().to_string()
    } else {
        format!("{}/{}", picker.matched(), picker.total())
    };
    let count_width = u16::try_from(cells(&count)).unwrap_or(u16::MAX);
    let [query_area, _, count_area] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(2),
        Constraint::Length(count_width),
    ])
    .areas(inner);
    frame.render_widget(Paragraph::new(count).dim(), count_area);

    let prompt = "❯ ";
    let room = usize::from(query_area.width).saturating_sub(cells(prompt) + 1);
    let query = tail(picker.filter(), room);
    let line = match picker.mode() {
        Mode::Navigate if picker.filter().is_empty() => Line::from(vec![
            Span::from(prompt).dim(),
            Span::from("/ to search").dim().italic(),
        ]),
        Mode::Navigate => Line::from(vec![
            Span::from(prompt).cyan(),
            Span::from(query.to_string()),
        ]),
        Mode::Search => Line::from(vec![
            Span::from(prompt).cyan().bold(),
            Span::from(query.to_string()),
        ]),
    };
    frame.render_widget(Paragraph::new(line), query_area);
    if searching {
        let typed = u16::try_from(cells(prompt) + cells(&query)).unwrap_or(u16::MAX);
        let end = query_area.right().saturating_sub(1);
        frame.set_cursor_position((query_area.x.saturating_add(typed).min(end), query_area.y));
    }
}

fn first_row_on_screen(previous: usize, selected: Option<usize>, height: u16) -> usize {
    let height = usize::from(height.max(1));
    match selected {
        Some(selected) if selected < previous => selected,
        Some(selected) if selected >= previous + height => selected + 1 - height,
        _ => previous,
    }
}

/// Column constraints, and the cells each text column can show (as the table lays them out).
struct Columns {
    constraints: [Constraint; 7],
    thread: usize,
    workspace: usize,
    agent: usize,
    status: usize,
}

impl Columns {
    /// Widths come from every thread, not just the rows on show, so opening a section or
    /// typing a search leaves the columns where they are. Only a popup too narrow for the
    /// titles on show sizes Status to the statuses on show, so there those can move it.
    fn new(items: &[Item], shown: &[&Item], width: u16, pin_icon: &str) -> Self {
        let longest = |field: fn(&Item) -> &str, floor: usize, cap: u16| {
            let widest = items
                .iter()
                .map(|item| cells(field(item)))
                .max()
                .unwrap_or(0);
            u16::try_from(widest.max(floor))
                .unwrap_or(u16::MAX)
                .min(cap)
        };
        let pin = u16::try_from(cells(pin_icon)).unwrap_or(1);
        let selection = u16::try_from(cells(HIGHLIGHT)).unwrap_or(2);
        // [workspace, agent, status]
        let mut lengths = [
            longest(|i| &i.location, 9, width / 4),
            longest(|i| &i.kind, 5, width / 5),
            longest(|i| &i.status, 6, width * 2 / 5),
        ];
        let mut gap = GAP;
        let thread_room = |lengths: &[u16; 3], gap: u16| {
            let used = selection + 1 + pin + 1 + 6 + 2 * gap + lengths.iter().sum::<u16>();
            width.saturating_sub(used)
        };
        // First, Status gives back the room it keeps for statuses not on show, as far as the
        // titles on show need it.
        if !shown.is_empty() {
            let to_u16 = |cells: usize| u16::try_from(cells).unwrap_or(u16::MAX);
            let shown_status = to_u16(shown.iter().map(|i| cells(&i.status)).max().unwrap_or(0));
            let wanted = to_u16(
                shown
                    .iter()
                    .map(|i| cells(i.row.label()) + if i.focused { cells(FOCUSED) } else { 0 })
                    .max()
                    .unwrap_or(0),
            )
            .clamp(MIN_THREAD, WIDE_THREAD);
            let short = wanted.saturating_sub(thread_room(&lengths, gap));
            lengths[2] = lengths[2]
                .saturating_sub(short)
                .max(shown_status.max(6).min(lengths[2]));
        }
        // Then narrow popups take room from Status (whose middle details drop first), the
        // extra column gaps, Agent and Workspace, before the title goes below MIN_THREAD.
        for step in [
            Some((2, 20)),
            None,
            Some((1, 5)),
            Some((0, 9)),
            Some((2, 10)),
        ] {
            let short = MIN_THREAD.saturating_sub(thread_room(&lengths, gap));
            if short == 0 {
                break;
            }
            match step {
                Some((column, floor)) => {
                    let length = &mut lengths[column];
                    *length = length.saturating_sub(short).max(floor.min(*length));
                }
                None => gap = 0,
            }
        }
        let [workspace, agent, status] = lengths;
        let constraints = [
            Constraint::Length(1),
            Constraint::Length(pin),
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(workspace + gap),
            Constraint::Length(agent + gap),
            Constraint::Length(status),
        ];
        let split = Layout::horizontal(constraints)
            .flex(Flex::Start)
            .spacing(1)
            .split(Rect::new(selection, 0, width.saturating_sub(selection), 1));
        let room = |i: usize, gap: u16| usize::from(split[i].width.saturating_sub(gap));
        Self {
            constraints,
            thread: room(3, 0),
            workspace: room(4, gap),
            agent: room(5, gap),
            status: room(6, 0),
        }
    }
}

/// Cuts `text` to `room` cells, ending in `…` when anything was cut.
fn ellipsize(text: &str, room: usize) -> Cow<'_, str> {
    if cells(text) <= room {
        return Cow::Borrowed(text);
    }
    if room == 0 {
        return Cow::Borrowed("");
    }
    let mut kept = String::new();
    let mut used = 0;
    for grapheme in Span::raw(text).styled_graphemes(Style::new()) {
        let width = cells(grapheme.symbol);
        if used + width + 1 > room {
            break;
        }
        kept.push_str(grapheme.symbol);
        used += width;
    }
    let kept = kept.trim_end().trim_end_matches('·').trim_end();
    Cow::Owned(format!("{kept}…"))
}

/// The end of `text` that fits `room` cells, starting with `…` when the start was cut.
fn tail(text: &str, room: usize) -> Cow<'_, str> {
    if cells(text) <= room {
        return Cow::Borrowed(text);
    }
    let span = Span::raw(text);
    let graphemes: Vec<&str> = span
        .styled_graphemes(Style::new())
        .map(|grapheme| grapheme.symbol)
        .collect();
    let mut used = cells("…");
    let mut start = graphemes.len();
    while start > 0 && used + cells(graphemes[start - 1]) <= room {
        start -= 1;
        used += cells(graphemes[start]);
    }
    Cow::Owned(format!("…{}", graphemes[start..].concat()))
}

/// Shortens a status, dropping middle details (like a countdown) before cutting the state
/// word, and keeping its last part (`closed`, `stays open`) whole.
fn fit_status(text: &str, room: usize) -> Cow<'_, str> {
    if cells(text) <= room {
        return Cow::Borrowed(text);
    }
    let parts: Vec<&str> = text.split(" · ").collect();
    let (Some(head), Some(last)) = (parts.first(), parts.last()) else {
        return ellipsize(text, room);
    };
    if parts.len() > 2 {
        let short = format!("{head} · {last}");
        if cells(&short) <= room {
            return Cow::Owned(short);
        }
    }
    if parts.len() == 1 {
        return ellipsize(text, room);
    }
    let marker = format!(" · {last}");
    if room < cells(&marker) + 2 {
        return ellipsize(text, room);
    }
    Cow::Owned(format!(
        "{}{marker}",
        ellipsize(head, room - cells(&marker))
    ))
}

fn row<'a>(
    item: &'a Item,
    number: Option<usize>,
    tick: usize,
    pin_icon: &'a str,
    columns: &Columns,
) -> Row<'a> {
    let number = match number {
        Some(n) if n <= 10 => (n % 10).to_string(),
        _ => String::new(),
    };
    let pin = if item.row.pinned {
        Span::from(pin_icon).blue()
    } else {
        Span::raw("")
    };
    let parked = item.row.park.is_some();
    let faint = Style::new().gray().dim();
    let glyph = match item.row.display {
        _ if item.target == Target::Closed => Span::styled("◌", faint),
        _ if parked => Span::styled("○", faint),
        Display::Working => Span::from(SPINNER[tick % SPINNER.len()]).yellow(),
        Display::Blocked => Span::from("◉").red(),
        Display::Done => Span::from("●").cyan(),
        Display::Unread(_) => Span::from("●").cyan().bold(),
        Display::Idle => Span::from("✓").green(),
        Display::Unknown => Span::styled("○", faint),
    };
    let unseen = item.row.attention() == Some(Attention::Unseen);
    let suffix = if item.focused { FOCUSED } else { "" };
    let title = item.row.label();
    let (label, suffix) = if cells(title) + cells(suffix) <= columns.thread {
        (Cow::Borrowed(title), suffix)
    } else if columns.thread >= cells(suffix) + MIN_LABEL {
        (ellipsize(title, columns.thread - cells(suffix)), suffix)
    } else {
        (ellipsize(title, columns.thread), "")
    };
    let mut thread = vec![if unseen {
        Span::from(label).bold()
    } else {
        Span::from(label)
    }];
    if !suffix.is_empty() {
        thread.push(Span::from(suffix).dim());
    }
    let status_style = match item.row.display {
        _ if parked => Style::new().dim(),
        Display::Working => Style::new().yellow(),
        Display::Blocked => Style::new().red(),
        Display::Done => Style::new().cyan(),
        Display::Unread(_) => Style::new().cyan().bold(),
        Display::Idle | Display::Unknown => Style::new().dim(),
    };
    let row_cells = [
        Cell::from(Span::from(number).blue()),
        Cell::from(pin),
        Cell::from(glyph),
        Cell::from(Line::from(thread)),
        Cell::from(Span::from(ellipsize(&item.location, columns.workspace)).dim()),
        Cell::from(Span::from(ellipsize(&item.kind, columns.agent)).dim()),
        Cell::from(Span::styled(
            fit_status(&item.status, columns.status),
            status_style,
        )),
    ];
    let row = Row::new(row_cells);
    if parked {
        row.add_modifier(Modifier::DIM)
    } else {
        row
    }
}

fn section_row(section: Section, count: usize, open: bool) -> Row<'static> {
    let name = match section {
        Section::Working => "working",
        Section::Snoozed => "snoozed",
        Section::Settled => "settled",
    };
    let fold = if open { "▾" } else { "▸" };
    Row::new([
        Cell::from(""),
        Cell::from(""),
        Cell::from(Span::from(fold).dim()),
        Cell::from(
            Line::from(vec![
                Span::from(name).bold(),
                Span::from(format!(" · {count}")),
            ])
            .dim(),
        ),
    ])
}

fn draw_empty(frame: &mut Frame, picker: &Picker, area: Rect) {
    let (headline, hint) = if picker.total() == 0 {
        ("No agents running".to_owned(), "esc/q close")
    } else {
        (
            format!("No matches for \"{}\"", picker.filter()),
            match picker.mode() {
                Mode::Search => "^u clears the search",
                Mode::Navigate => "esc clears the search",
            },
        )
    };
    let top = area.y + area.height / 3;
    let text = vec![Line::from(headline), Line::from(hint).dim()];
    let rect = Rect {
        y: top,
        height: area.height.saturating_sub(top - area.y),
        ..area
    };
    frame.render_widget(Paragraph::new(text).alignment(Alignment::Center), rect);
}

type Hint = (&'static str, Cow<'static, str>);

fn hints(pairs: &[Hint]) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for (i, (key, action)) in pairs.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::raw(*key));
        spans.push(Span::from(format!(" {action}")).dim());
    }
    Line::from(spans)
}

/// Hints that fit `width`, dropping whole pairs in `droppable` order rather than cutting one.
fn fitted_hints(mut pairs: Vec<Hint>, droppable: &[&str], width: usize) -> Line<'static> {
    for key in droppable {
        if hints(&pairs).width() <= width {
            break;
        }
        pairs.retain(|(k, _)| k != key);
    }
    hints(&pairs)
}

/// Cells as the buffer lays them out, grapheme by grapheme; a whole-string width can differ.
fn cells(text: &str) -> usize {
    Span::raw(text)
        .styled_graphemes(Style::new())
        .map(|grapheme| Span::raw(grapheme.symbol).width())
        .sum()
}

/// The rename prompt; `room` is what the title (or its placeholder) may take.
fn rename_line(text: &str, room: usize) -> Line<'static> {
    let shown = if text.is_empty() {
        Span::from(ellipsize("automatic title", room).into_owned())
            .dim()
            .italic()
    } else {
        Span::raw(text.to_owned())
    };
    Line::from(vec![
        Span::raw(" "),
        Span::from("rename").cyan().bold(),
        Span::raw(": "),
        shown,
        Span::raw("  enter"),
        Span::from(" save").dim(),
        Span::raw("  esc"),
        Span::from(" cancel").dim(),
    ])
}

/// `verb “label”punct options  esc cancel`, shortening the label, then dropping it, then
/// `esc cancel`, so the options always show.
fn labelled_prompt(
    verb: Span<'static>,
    label: &str,
    punct: &str,
    options: Vec<Span<'static>>,
    width: usize,
) -> Line<'static> {
    let cancel = [Span::raw("  esc"), Span::from(" cancel").dim()];
    let fixed: usize = 1
        + verb.width()
        + cells(punct)
        + options.iter().map(Span::width).sum::<usize>()
        + cancel.iter().map(Span::width).sum::<usize>();
    let room = width.saturating_sub(fixed + cells(" “”"));
    let quoted = if cells(label) <= room || room >= MIN_LABEL {
        Some(ellipsize(label, room))
    } else {
        None
    };
    let mut spans = vec![Span::raw(" "), verb];
    if let Some(label) = quoted {
        spans.push(Span::raw(format!(" “{label}”")));
    }
    spans.push(Span::raw(punct.to_owned()));
    spans.extend(options);
    if Line::from(spans.clone()).width() + cancel.iter().map(Span::width).sum::<usize>() <= width {
        spans.extend(cancel);
    }
    Line::from(spans)
}

fn new_agent_line(prompt: &NewAgentPrompt, width: usize) -> (Line<'static>, Option<usize>) {
    if let Some(text) = &prompt.typing_branch {
        let head = " new worktree on branch: ";
        let room = width.saturating_sub(cells(head) + cells("  enter ok  esc back"));
        let text = tail(text, room);
        let line = Line::from(vec![
            Span::raw(" new worktree").cyan().bold(),
            Span::raw(format!(" on branch: {text}")),
            Span::raw("  enter"),
            Span::from(" ok").dim(),
            Span::raw("  esc"),
            Span::from(" back").dim(),
        ]);
        return (line, Some(cells(head) + cells(&text)));
    }
    let mut options: Vec<Span<'static>> = NEW_AGENTS
        .iter()
        .enumerate()
        .flat_map(|(i, agent)| {
            [
                Span::raw(format!("  {}", i + 1)),
                Span::from(format!(" {agent}")).dim(),
            ]
        })
        .collect();
    options.extend([Span::raw("  w"), Span::from(" new worktree").dim()]);
    let punct = match &prompt.branch {
        Some(branch) => format!(" on new worktree {branch}"),
        None => String::new(),
    };
    let verb = Span::from("new agent in").cyan().bold();
    (
        labelled_prompt(verb, &prompt.label, &punct, options, width),
        None,
    )
}

/// The footer prompt, if one is open, and where the typing cursor sits in it.
fn prompt_line(picker: &Picker, width: usize) -> Option<(Line<'static>, Option<usize>)> {
    Some(match picker.prompt()? {
        Prompt::NewAgent(prompt) => new_agent_line(prompt, width),
        Prompt::Rename(prompt) => {
            let room = width.saturating_sub(cells(" rename: ") + cells("  enter save  esc cancel"));
            let text = tail(&prompt.text, room);
            let cursor = cells(" rename: ") + cells(&text);
            (rename_line(&text, room), Some(cursor))
        }
        Prompt::Forget(prompt) => {
            let options = vec![Span::raw("  y"), Span::from(" yes").dim()];
            let verb = Span::from("forget").red().bold();
            (
                labelled_prompt(verb, &prompt.label, "?", options, width),
                None,
            )
        }
        Prompt::Close(prompt) => {
            let options = vec![
                Span::raw("  y"),
                Span::from(" close").dim(),
                Span::raw("  n"),
                Span::from(" settle, keep it open").dim(),
            ];
            let verb = Span::from("close").red().bold();
            (
                labelled_prompt(
                    verb,
                    &prompt.label,
                    " for good? (can't resume)",
                    options,
                    width,
                ),
                None,
            )
        }
        Prompt::Snooze(prompt) => {
            let options = prompt
                .presets
                .iter()
                .enumerate()
                .flat_map(|(i, &(preset, offered))| {
                    let digit = Span::raw(format!("  {}", i + 1));
                    let label = Span::from(format!(" {}", preset.label())).dim();
                    if offered {
                        [digit, label]
                    } else {
                        [digit.dim().crossed_out(), label.crossed_out()]
                    }
                })
                .collect();
            let verb = Span::from("snooze").yellow().bold();
            (
                labelled_prompt(verb, &prompt.label, "", options, width),
                None,
            )
        }
    })
}

fn footer_line(picker: &Picker, width: usize) -> (Line<'static>, Option<usize>) {
    if let Some(prompt) = prompt_line(picker, width) {
        return prompt;
    }
    if let Some(message) = picker.message() {
        let mark = if picker.message_is_error() {
            vec![
                Span::from(" ✗ ").red().bold(),
                Span::from(message.to_owned()).red(),
            ]
        } else {
            vec![Span::from(" • ").blue(), Span::raw(message.to_owned())]
        };
        return (Line::from(mark), None);
    }
    let mut row_hints = picker.hints().into_iter().peekable();
    let mut pairs: Vec<(&str, &str)> = row_hints
        .next_if(|(key, _)| *key == "enter")
        .into_iter()
        .collect();
    let owned = |pairs: Vec<(&'static str, &'static str)>| -> Vec<Hint> {
        pairs
            .into_iter()
            .map(|(k, a)| (k, Cow::Borrowed(a)))
            .collect()
    };
    let line = match picker.mode() {
        Mode::Navigate => {
            pairs.extend([("j/k", "move"), ("/", "search")]);
            pairs.extend(row_hints);
            let undo_at = pairs.len();
            if picker.filter().is_empty() {
                pairs.push(("esc/q", "close"));
            } else {
                pairs.extend([("esc", "clear search"), ("q", "close")]);
            }
            pairs.extend([("n", "new agent"), ("1-9/0", "open")]);
            let mut pairs = owned(pairs);
            if let Some((verb, label)) = picker.undo() {
                let label = ellipsize(label, MIN_LABEL * 3);
                pairs.insert(undo_at, ("U", format!("undo {verb} “{label}”").into()));
                if hints(&pairs).width() > width {
                    pairs[undo_at].1 = Cow::Borrowed("undo");
                }
            }
            fitted_hints(
                pairs,
                &["1-9/0", "n", "j/k", "/", "r", "p", "u", "U"],
                width,
            )
        }
        Mode::Search => {
            pairs.push(("esc", "done"));
            if picker.selected_row().is_some() {
                pairs.push(("^j/^k", "move"));
            }
            pairs.extend([("^u", "clear"), ("^w", "delete word")]);
            fitted_hints(owned(pairs), &["^w", "^u", "^j/^k"], width)
        }
    };
    (line, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::picker::{Effect, Item, Picker};
    use std::collections::BTreeSet;

    use crate::triage::{Action, Fixture, Section, Status};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::style::Modifier;

    const NOW: i64 = 1_793_710_800;

    fn listed(fixture: &Fixture) -> Vec<Item> {
        Item::projected(fixture, NOW)
    }

    /// Pins each thread's status to the text these renders were first written against.
    fn with_statuses(mut items: Vec<Item>, statuses: &[&str]) -> Vec<Item> {
        assert_eq!(items.len(), statuses.len());
        for (item, status) in items.iter_mut().zip(statuses) {
            (*status).clone_into(&mut item.status);
        }
        items
    }

    fn idle(count: usize) -> Vec<Item> {
        let names: Vec<(String, String)> = (0..count)
            .map(|i| (format!("p{i}"), format!("agent {i}")))
            .collect();
        let agents: Vec<(&str, &str, Status)> = names
            .iter()
            .map(|(pane, label)| (pane.as_str(), label.as_str(), Status::Idle))
            .collect();
        listed(&Fixture::new(NOW, &agents))
    }

    fn read_closed(label: &str) -> Fixture {
        Fixture::new(NOW, &[("p2", label, Status::Idle)])
            .act("p2", Action::ToggleUnread)
            .close("p2")
            .act("p2", Action::ToggleUnread)
    }

    fn picker() -> Picker {
        let fixture = Fixture::new(
            NOW,
            &[
                ("p1", "api refactor", Status::Working),
                ("p2", "fix flaky test", Status::Done),
                ("p3", "release notes", Status::Idle),
            ],
        )
        .act("p1", Action::TogglePin)
        .act("p3", Action::ToggleSettle);
        let mut items = with_statuses(listed(&fixture), &["working 4m", "done 2m", "settled"]);
        items[1].focused = true;
        Picker::new(items, Some("p2"), &BTreeSet::from([Section::Settled]))
    }

    fn render(
        picker: &mut Picker,
        width: u16,
        height: u16,
    ) -> (Vec<String>, ratatui::buffer::Buffer) {
        render_previewing(picker, width, height, &Preview::Note(""))
    }

    fn render_previewing(
        picker: &mut Picker,
        width: u16,
        height: u16,
        preview: &Preview,
    ) -> (Vec<String>, ratatui::buffer::Buffer) {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| draw(frame, picker, 0, "P", preview))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let lines = (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol().to_owned())
                    .collect::<String>()
            })
            .collect();
        (lines, buffer)
    }

    fn press(picker: &mut Picker, code: KeyCode) {
        picker.key(KeyEvent::new(code, KeyModifiers::NONE), NOW, &chrono::Utc);
    }

    #[test]
    fn a_tall_picker_shows_the_end_of_the_selected_threads_screen_below_the_list() {
        let screen = (1..=40)
            .map(|i| format!("screen row {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (lines, _) = render_previewing(&mut picker(), 100, 30, &Preview::Screen(&screen));
        let at = |text: &str| lines.iter().position(|line| line.contains(text));
        let heading = at("screen · fix flaky test").expect("a preview heading");
        assert!(at("release notes").unwrap() < heading);
        assert_eq!(at("screen row 40"), Some(28 - 1));
        assert_eq!(lines[28].trim(), "─".repeat(98));
        assert!(lines[29].contains("esc/q close"));
        assert_eq!(at("screen row 32"), Some(heading + 1), "{lines:#?}");
    }

    #[test]
    fn the_preview_says_why_a_thread_has_no_screen_and_when_a_read_failed() {
        let note = "closed: no screen until it is reopened";
        let (lines, _) = render_previewing(&mut picker(), 100, 30, &Preview::Note(note));
        assert!(lines.iter().any(|line| line.contains(note)));

        let failed = Preview::Failed("herdr closed the socket");
        let (lines, buffer) = render_previewing(&mut picker(), 100, 30, &failed);
        let y = lines
            .iter()
            .position(|line| line.contains("can't read its screen: herdr closed the socket"))
            .unwrap();
        let x = u16::try_from(lines[y].find('c').unwrap()).unwrap();
        assert_eq!(buffer[(x, u16::try_from(y).unwrap())].fg, Color::Red);
    }

    #[test]
    fn a_short_picker_drops_the_preview_before_the_list_shrinks_below_eight_rows() {
        let screen = Preview::Screen("prompt");
        let shows_preview = |height| {
            let (lines, _) = render_previewing(
                &mut Picker::new(idle(30), None, &BTreeSet::new()),
                100,
                height,
                &screen,
            );
            lines.iter().any(|line| line.contains("prompt"))
        };
        assert!(!shows_preview(20));
        assert!(shows_preview(21));

        let mut many = Picker::new(idle(30), None, &BTreeSet::new());
        let (lines, _) = render_previewing(&mut many, 100, 21, &screen);
        let listed = lines.iter().filter(|line| line.contains("idle")).count();
        assert_eq!(listed, 8);

        let (lines, _) = render_previewing(&mut many, 100, 40, &screen);
        let listed = lines.iter().filter(|line| line.contains("idle")).count();
        assert_eq!(listed, 16, "the list takes half the room");
    }

    #[test]
    fn the_preview_holds_its_place_as_threads_are_added() {
        let screen = Preview::Screen("prompt");
        let heading_row = |count| {
            let mut picker = Picker::new(idle(count), None, &BTreeSet::new());
            let (lines, _) = render_previewing(&mut picker, 100, 40, &screen);
            lines.iter().position(|line| line.contains("screen · "))
        };
        let first = heading_row(2);
        assert!(first.is_some());
        assert_eq!(heading_row(3), first);
        assert_eq!(heading_row(30), first);
    }

    #[test]
    fn navigate_layout_has_search_box_numbered_rows_and_triage_hints() {
        let (lines, _) = render(&mut picker(), 100, 14);
        assert!(lines[0].trim_start().starts_with('╭'));
        assert!(lines[1].contains("❯ / to search") && lines[1].trim_end().ends_with("3 │"));
        assert!(lines[2].trim_start().starts_with('╰'));
        assert!(
            ["#", "Thread", "Workspace", "Agent", "Status"]
                .iter()
                .all(|h| lines[4].contains(h))
        );
        assert!(lines[5].contains("────"));
        assert!(
            lines[6].contains("1 P")
                && lines[6].contains("api refactor")
                && lines[6].contains("working 4m")
        );
        assert!(lines[7].contains("▎ 2") && lines[7].contains("fix flaky test (focused)"));
        assert!(lines[8].contains("▾ settled · 1"), "{}", lines[8]);
        assert!(
            lines[9].contains('3')
                && lines[9].contains("release notes")
                && lines[9].contains("settled")
        );
        assert!(lines[12].contains("────"));
        assert!(lines[13].contains("s settle  z snooze  u read  p pin  r rename  esc/q close"));
        assert_eq!(lines.iter().filter(|l| l.contains('│')).count(), 1);
    }

    #[test]
    fn parked_rows_are_dimmed() {
        let (lines, buffer) = render(&mut picker(), 100, 14);
        let x = lines[9]
            .find("release")
            .map(|byte| lines[9][..byte].chars().count())
            .unwrap();
        assert!(
            buffer[(u16::try_from(x).unwrap(), 9)]
                .modifier
                .contains(Modifier::DIM)
        );
    }

    #[test]
    fn snooze_prompt_replaces_the_hints() {
        let mut picker = picker();
        press(&mut picker, KeyCode::Char('z'));
        let (lines, _) = render(&mut picker, 120, 14);
        assert!(
            lines[13].contains(
                "snooze “fix flaky test”  1 1h  2 3h  3 today 18:00  4 tomorrow 09:00  5 next Mon 09:00  esc cancel"
            )
        );
    }

    #[test]
    fn an_evening_preset_too_close_to_offer_stays_in_place_crossed_out() {
        let mut picker = picker();
        let evening = NOW + 4 * 3_600 + 40 * 60;
        picker.key(
            KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE),
            evening,
            &chrono::Utc,
        );
        let (lines, buffer) = render(&mut picker, 120, 14);
        assert!(
            lines[13].contains("3 today 18:00  4 tomorrow 09:00"),
            "{}",
            lines[13]
        );
        let x = |text: &str| {
            let byte = lines[13].find(text).unwrap();
            u16::try_from(lines[13][..byte].chars().count()).unwrap()
        };
        let crossed = |x| buffer[(x, 13)].modifier.contains(Modifier::CROSSED_OUT);
        assert!(crossed(x("today")) && crossed(x("3 today")));
        assert!(!crossed(x("tomorrow")) && !crossed(x("4 tomorrow")));
    }

    #[test]
    fn settling_an_agent_that_cannot_be_resumed_asks_in_the_footer() {
        let fixture = Fixture::new(NOW, &[("p1", "fix flaky test", Status::Done)]);
        let mut items = listed(&fixture);
        items[0].row.thread.session = None;
        let mut picker = Picker::new(items, Some("p1"), &BTreeSet::new());
        press(&mut picker, KeyCode::Char('s'));
        let (lines, _) = render(&mut picker, 120, 14);
        assert!(
            lines[13].contains(
                "close “fix flaky test” for good? (can't resume)  y close  n settle, keep it open  esc cancel"
            ),
            "{}",
            lines[13]
        );
    }

    #[test]
    fn the_new_agent_prompt_offers_agents_and_a_worktree() {
        let mut picker = picker();
        press(&mut picker, KeyCode::Char('n'));
        let (lines, _) = render(&mut picker, 120, 14);
        assert!(
            lines[13].contains(
                "new agent in “acme-api”  1 claude  2 codex  3 opencode  4 pi  w new worktree  esc cancel"
            ),
            "{}",
            lines[13]
        );
        press(&mut picker, KeyCode::Char('w'));
        for c in "fix/x".chars() {
            press(&mut picker, KeyCode::Char(c));
        }
        let (lines, _) = render(&mut picker, 120, 14);
        assert!(
            lines[13].contains("new worktree on branch: fix/x  enter ok  esc back"),
            "{}",
            lines[13]
        );
        press(&mut picker, KeyCode::Enter);
        let (lines, _) = render(&mut picker, 120, 14);
        assert!(
            lines[13].contains("new agent in “acme-api” on new worktree fix/x  1 claude"),
            "{}",
            lines[13]
        );
    }

    #[test]
    fn refusals_show_in_the_footer() {
        let mut picker = picker();
        picker.notify("can't settle a working agent".into());
        let (lines, _) = render(&mut picker, 100, 14);
        assert!(lines[13].contains("✗ can't settle a working agent"));
    }

    #[test]
    fn search_mode_shows_the_query_and_hides_row_numbers() {
        let mut picker = picker();
        press(&mut picker, KeyCode::Char('/'));
        press(&mut picker, KeyCode::Char('f'));
        let (lines, _) = render(&mut picker, 100, 14);
        assert!(lines[1].contains("❯ f"));
        assert!(!lines[6].contains("1 "));
        assert!(lines[13].contains("enter focus  esc done"));
    }

    #[test]
    fn empty_states_explain_themselves() {
        let (lines, _) = render(
            &mut Picker::new(Vec::new(), None, &BTreeSet::new()),
            100,
            14,
        );
        assert!(lines.iter().any(|l| l.contains("No agents running")));
        let mut picker = picker();
        press(&mut picker, KeyCode::Char('/'));
        press(&mut picker, KeyCode::Char('x'));
        press(&mut picker, KeyCode::Char('q'));
        let (lines, _) = render(&mut picker, 100, 14);
        assert!(lines.iter().any(|l| l.contains("No matches for \"xq\"")));
    }

    #[test]
    fn digits_follow_the_rows_on_screen_after_scrolling() {
        let mut picker = Picker::new(idle(12), None, &BTreeSet::new());
        press(&mut picker, KeyCode::Char('k'));
        let (lines, _) = render(&mut picker, 100, 12);
        let first = lines[6].clone();
        assert!(first.contains("1 ") && first.contains("agent 8"), "{first}");
        let effect = picker.key(
            KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE),
            NOW,
            &chrono::Utc,
        );
        assert_eq!(effect, crate::picker::Effect::Focus("p8".into()));
    }

    #[test]
    fn long_queries_keep_the_cursor_inside_the_search_box() {
        let mut picker = picker();
        press(&mut picker, KeyCode::Char('/'));
        for _ in 0..150 {
            press(&mut picker, KeyCode::Char('x'));
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 14)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut picker, 0, "P", &Preview::Note("")))
            .unwrap();
        let cursor = terminal.get_cursor_position().unwrap();
        assert!(cursor.x < 78, "cursor at {cursor:?}");
    }

    #[test]
    fn a_wide_pin_icon_gets_its_full_width() {
        let mut terminal = Terminal::new(TestBackend::new(100, 14)).unwrap();
        let mut picker = picker();
        terminal
            .draw(|frame| draw(frame, &mut picker, 0, "PIN", &Preview::Note("")))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let row: String = (0..100)
            .map(|x| buffer[(x, 6)].symbol().to_owned())
            .collect();
        assert!(row.contains("1 PIN"), "{row}");
    }

    #[test]
    fn digits_past_the_rows_on_screen_do_nothing() {
        let mut picker = Picker::new(idle(12), None, &BTreeSet::new());
        render(&mut picker, 100, 12);
        let five = KeyEvent::new(KeyCode::Char('5'), KeyModifiers::NONE);
        assert_eq!(
            picker.key(five, NOW, &chrono::Utc),
            crate::picker::Effect::None
        );
    }

    #[test]
    fn collapsed_sections_show_a_count_and_no_number() {
        let fixture = Fixture::new(
            NOW,
            &[
                ("p1", "api refactor", Status::Idle),
                ("p4", "bench run", Status::Idle),
                ("p3", "release notes", Status::Idle),
            ],
        )
        .act("p4", Action::Snooze(NOW + 60))
        .act("p3", Action::ToggleSettle);
        let items = with_statuses(listed(&fixture), &["idle", "snoozed → 14:30", "settled"]);
        let mut picker = Picker::new(items, None, &BTreeSet::new());
        let (lines, _) = render(&mut picker, 100, 14);
        assert!(
            lines[7].contains("▸ snoozed · 1") && !lines[7].contains('2'),
            "{}",
            lines[7]
        );
        assert!(lines[8].contains("▸ settled · 1"), "{}", lines[8]);
        assert!(!lines.iter().any(|l| l.contains("release notes")));
    }

    #[test]
    fn leaving_search_keeps_the_filter_visible_and_offers_to_clear_it() {
        let mut picker = picker();
        press(&mut picker, KeyCode::Char('/'));
        let (lines, _) = render(&mut picker, 100, 14);
        assert!(lines[13].contains("esc done  ^j/^k move"), "{}", lines[13]);
        press(&mut picker, KeyCode::Char('f'));
        press(&mut picker, KeyCode::Char('l'));
        press(&mut picker, KeyCode::Esc);
        let (lines, _) = render(&mut picker, 120, 14);
        assert!(
            lines[1].contains("❯ fl") && lines[1].contains("1/3"),
            "{}",
            lines[1]
        );
        assert!(
            lines[13].contains("esc clear search  q close"),
            "{}",
            lines[13]
        );
    }

    #[test]
    fn closed_threads_are_marked_and_offer_reopen_and_forget() {
        let fixture = Fixture::new(
            NOW,
            &[
                ("p1", "api refactor", Status::Idle),
                ("p2", "old spike", Status::Idle),
            ],
        )
        .act("p2", Action::ToggleUnread)
        .close("p2")
        .act("p2", Action::ToggleUnread);
        let mut picker = Picker::new(listed(&fixture), None, &BTreeSet::new());
        press(&mut picker, KeyCode::Char('j'));
        let (lines, _) = render(&mut picker, 110, 14);
        assert!(
            lines[7].contains("◌ old spike") && lines[7].contains("idle · closed"),
            "{}",
            lines[7]
        );
        assert!(
            lines[13].contains("enter reopen") && lines[13].contains("D forget"),
            "{}",
            lines[13]
        );
        press(&mut picker, KeyCode::Char('D'));
        let (lines, _) = render(&mut picker, 110, 14);
        assert!(
            lines[13].contains("forget “old spike”?  y yes"),
            "{}",
            lines[13]
        );
    }

    #[test]
    fn search_hints_name_what_enter_does_for_the_selection() {
        let mut picker = Picker::new(listed(&read_closed("old spike")), None, &BTreeSet::new());
        press(&mut picker, KeyCode::Char('/'));
        let (lines, _) = render(&mut picker, 110, 14);
        assert!(lines[13].contains("enter reopen"), "{}", lines[13]);
    }

    #[test]
    fn long_status_text_keeps_its_closed_or_stays_open_marker() {
        let fixture = Fixture::new(NOW, &[("p1", "bench run", Status::Idle)])
            .act("p1", Action::Snooze(NOW + 60));
        let parked = with_statuses(listed(&fixture), &["snoozed → tmrw 09:00 · stays open"]);
        let mut picker = Picker::new(parked, None, &BTreeSet::from([Section::Snoozed]));
        let (lines, _) = render(&mut picker, 100, 14);
        assert!(
            lines.iter().any(|l| l.contains("· stays open")),
            "{lines:#?}"
        );
    }

    #[test]
    fn narrow_popups_shorten_the_status_but_keep_its_marker() {
        let fixture = Fixture::new(NOW, &[("p1", "bench run", Status::Idle)])
            .act("p1", Action::Snooze(NOW + 60));
        let parked = with_statuses(listed(&fixture), &["snoozed → tmrw 09:00 · stays open"]);
        let mut picker = Picker::new(parked, None, &BTreeSet::from([Section::Snoozed]));
        let (lines, _) = render(&mut picker, 80, 14);
        assert!(lines[7].contains("… · stays open"), "{}", lines[7]);
    }

    #[test]
    fn notices_that_are_not_errors_have_no_error_mark() {
        let mut picker = picker();
        picker.inform("kept open: it is the last pane in its workspace".into());
        let (lines, _) = render(&mut picker, 110, 14);
        assert!(
            lines[13].contains("• kept open") && !lines[13].contains('✗'),
            "{}",
            lines[13]
        );
    }

    #[derive(Debug, PartialEq)]
    enum Pressed {
        Does(Effect),
        Asks(&'static str),
        Says(&'static str),
    }

    fn applies(pane: &str, action: Action) -> Pressed {
        let key = format!("k-{pane}");
        Pressed::Does(Effect::Apply { key, action })
    }

    fn assert_keys(items: &[Item], label: &str, keys: &[(KeyCode, Option<&str>, Pressed)]) {
        let open = BTreeSet::from([Section::Working, Section::Snoozed, Section::Settled]);
        for (key, hint, pressed) in keys {
            let mut picker = Picker::new(items.to_vec(), None, &open);
            let at = picker
                .rows()
                .iter()
                .position(|row| matches!(row, ListRow::Agent(item) if item.row.label() == label))
                .unwrap_or_else(|| panic!("no row {label}"));
            for _ in 0..at {
                press(&mut picker, KeyCode::Char('j'));
            }
            let (lines, _) = render(&mut picker, 200, 14);
            let footer = format!("{} ", lines[13].trim_end());
            let name = match key {
                KeyCode::Char(c) => c.to_string(),
                _ => "enter".into(),
            };
            match hint {
                Some(hint) => assert!(footer.contains(&format!(" {name} {hint} ")), "{footer}"),
                None => assert!(!footer.contains(&format!(" {name} ")), "{footer}"),
            }
            let effect = picker.key(KeyEvent::new(*key, KeyModifiers::NONE), NOW, &chrono::Utc);
            let seen = if effect != Effect::None {
                Pressed::Does(effect)
            } else if let Some(prompt) = picker.prompt() {
                Pressed::Asks(match prompt {
                    Prompt::NewAgent(_) => "new agent",
                    Prompt::Rename(_) => "rename",
                    Prompt::Forget(_) => "forget",
                    Prompt::Close(_) => "close for good",
                    Prompt::Snooze(_) => "snooze",
                })
            } else {
                let said = picker.message().unwrap_or_default();
                assert!(
                    matches!(pressed, Pressed::Says(expected) if *expected == said),
                    "{label}: {name} said {said:?}, not {pressed:?}"
                );
                continue;
            };
            assert_eq!(seen, *pressed, "{label}: {name}");
        }
    }

    #[test]
    fn the_footer_names_what_each_key_does_on_a_parked_herdr_row() {
        let fixture = Fixture::new(
            NOW,
            &[
                ("p1", "settled", Status::Idle),
                ("p2", "snoozed", Status::Idle),
                ("p3", "pinned and snoozed", Status::Idle),
                ("p4", "pinned and settled on exit", Status::Idle),
            ],
        )
        .act("p1", Action::ToggleSettle)
        .act("p2", Action::Snooze(NOW + 60))
        .act("p3", Action::TogglePin)
        .act("p3", Action::Snooze(NOW + 60))
        .act("p4", Action::TogglePin)
        .close("p4");
        let items = listed(&fixture);
        let key = KeyCode::Char;
        assert_keys(
            &items,
            "settled",
            &[
                (
                    KeyCode::Enter,
                    Some("focus"),
                    Pressed::Does(Effect::Focus("p1".into())),
                ),
                (
                    key('s'),
                    Some("unsettle"),
                    applies("p1", Action::ToggleSettle),
                ),
                (key('z'), Some("snooze"), Pressed::Asks("snooze")),
            ],
        );
        assert_keys(
            &items,
            "snoozed",
            &[
                (
                    key('s'),
                    Some("settle"),
                    applies("p2", Action::ToggleSettle),
                ),
                (key('z'), Some("wake"), applies("p2", Action::Wake)),
                (key('p'), Some("pin"), applies("p2", Action::TogglePin)),
            ],
        );
        assert_keys(
            &items,
            "pinned and snoozed",
            &[
                (key('z'), Some("wake"), applies("p3", Action::Wake)),
                (key('p'), Some("pin"), applies("p3", Action::TogglePin)),
            ],
        );
        let pins = applies("p4", Action::TogglePin);
        assert_keys(
            &items,
            "pinned and settled on exit",
            &[(key('p'), Some("pin"), pins)],
        );
    }

    #[test]
    fn the_footer_names_what_each_key_does_on_an_unparked_herdr_row() {
        let fixture = Fixture::new(
            NOW,
            &[
                ("p1", "done and pinned", Status::Done),
                ("p2", "settling", Status::Working),
                ("p3", "blocked", Status::Blocked),
                ("p4", "closed", Status::Idle),
                ("p5", "idle", Status::Idle),
            ],
        )
        .act("p1", Action::TogglePin)
        .act("p2", Action::ToggleSettle)
        .act("p4", Action::ToggleUnread)
        .close("p4")
        .act("p4", Action::ToggleUnread);
        let mut items = listed(&fixture);
        let key = KeyCode::Char;
        assert_keys(
            &items,
            "done and pinned",
            &[
                (key('u'), Some("read"), applies("p1", Action::ToggleUnread)),
                (key('p'), Some("unpin"), applies("p1", Action::TogglePin)),
            ],
        );
        let cancels = applies("p2", Action::ToggleSettle);
        assert_keys(
            &items,
            "settling",
            &[
                (key('s'), Some("cancel settle"), cancels),
                (
                    key('u'),
                    None,
                    Pressed::Says("can't mark unread a working agent"),
                ),
            ],
        );
        assert_keys(
            &items,
            "blocked",
            &[
                (
                    key('s'),
                    None,
                    Pressed::Says("can't settle a blocked agent"),
                ),
                (
                    key('u'),
                    None,
                    Pressed::Says("can't mark unread a blocked agent"),
                ),
            ],
        );
        assert_keys(
            &items,
            "closed",
            &[
                (
                    KeyCode::Enter,
                    Some("reopen"),
                    applies("p4", Action::Reopen),
                ),
                (
                    key('u'),
                    Some("unread"),
                    applies("p4", Action::ToggleUnread),
                ),
                (key('r'), Some("rename"), Pressed::Asks("rename")),
                (key('D'), Some("forget"), Pressed::Asks("forget")),
            ],
        );
        assert_keys(
            &items,
            "idle",
            &[
                (
                    key('s'),
                    Some("settle"),
                    applies("p5", Action::ToggleSettle),
                ),
                (key('z'), Some("snooze"), Pressed::Asks("snooze")),
                (
                    key('u'),
                    Some("unread"),
                    applies("p5", Action::ToggleUnread),
                ),
                (key('p'), Some("pin"), applies("p5", Action::TogglePin)),
                (key('r'), Some("rename"), Pressed::Asks("rename")),
                (
                    key('D'),
                    None,
                    Pressed::Says("only closed threads can be forgotten"),
                ),
            ],
        );
        let unresumable = items.iter_mut().find(|item| item.row.label() == "idle");
        unresumable.unwrap().row.thread.session = None;
        let asks = Pressed::Asks("close for good");
        assert_keys(&items, "idle", &[(key('s'), Some("settle"), asks)]);
    }

    #[test]
    fn the_footer_names_what_each_key_does_on_a_t3_row() {
        use crate::t3::Op;
        let items = Item::t3_shelf(NOW);
        let t3 = |thread: &str, op: Op| {
            let thread = thread.to_owned();
            Pressed::Does(Effect::T3 { thread, op })
        };
        let key = KeyCode::Char;
        let opens = Effect::OpenT3("t3code://threads/env/t3-done".into());
        let t3_only = "rename or forget T3 threads in T3";
        assert_keys(
            &items,
            "t3-done",
            &[
                (KeyCode::Enter, Some("open in T3"), Pressed::Does(opens)),
                (key('s'), Some("settle"), t3("t3-done", Op::Settle)),
                (key('z'), Some("snooze"), Pressed::Asks("snooze")),
                (
                    key('u'),
                    None,
                    Pressed::Says("T3 marks a thread read when you open it"),
                ),
                (key('p'), Some("pin"), t3("t3-done", Op::Pin)),
                (key('r'), None, Pressed::Says(t3_only)),
                (key('D'), None, Pressed::Says(t3_only)),
            ],
        );
        let unread = t3("t3-seen", Op::MarkUnread);
        assert_keys(&items, "t3-seen", &[(key('u'), Some("unread"), unread)]);
        let unpins = t3("t3-pinned", Op::Unpin);
        assert_keys(&items, "t3-pinned", &[(key('p'), Some("unpin"), unpins)]);
        let wakes = t3("t3-snoozed", Op::Unsnooze);
        let still_unpins = t3("t3-snoozed", Op::Unpin);
        assert_keys(
            &items,
            "t3-snoozed",
            &[
                (key('z'), Some("wake"), wakes),
                (key('p'), Some("unpin"), still_unpins),
            ],
        );
        let unsettles = t3("t3-settled", Op::Unsettle);
        assert_keys(
            &items,
            "t3-settled",
            &[(key('s'), Some("unsettle"), unsettles)],
        );
    }

    #[test]
    fn the_footer_names_what_enter_does_on_a_section_header() {
        let fixture = Fixture::new(NOW, &[("p1", "release notes", Status::Idle)])
            .act("p1", Action::ToggleSettle);
        for (open, hint) in [
            (BTreeSet::new(), "enter expand"),
            (BTreeSet::from([Section::Settled]), "enter collapse"),
        ] {
            let mut picker = Picker::new(listed(&fixture), None, &open);
            assert!(picker.selected().is_none(), "the header is selected");
            let (lines, _) = render(&mut picker, 200, 14);
            assert!(lines[13].contains(hint), "{}", lines[13]);
            assert_eq!(
                picker.key(KeyEvent::from(KeyCode::Enter), NOW, &chrono::Utc),
                Effect::ToggleSection(Section::Settled)
            );
        }
    }

    #[test]
    fn a_selected_section_header_only_offers_what_works_on_it() {
        let fixture = Fixture::new(NOW, &[("p1", "release notes", Status::Idle)])
            .act("p1", Action::ToggleSettle);
        let mut picker = Picker::new(listed(&fixture), None, &BTreeSet::new());
        let (lines, _) = render(&mut picker, 110, 14);
        assert!(lines[13].contains("enter expand"), "{}", lines[13]);
        assert!(
            !lines[13].contains("settle") && !lines[13].contains("pin"),
            "{}",
            lines[13]
        );
        press(&mut picker, KeyCode::Char('/'));
        press(&mut picker, KeyCode::Char('n'));
        press(&mut picker, KeyCode::Esc);
        press(&mut picker, KeyCode::Char('k'));
        let (lines, _) = render(&mut picker, 110, 14);
        assert!(
            !lines[13].contains("enter"),
            "sections stay open while filtered: {}",
            lines[13]
        );
    }

    #[test]
    fn undo_is_offered_only_when_there_is_something_to_undo_and_names_it() {
        let mut picker = picker();
        let (lines, _) = render(&mut picker, 160, 14);
        assert!(!lines[13].contains("U undo"), "{}", lines[13]);
        picker.set_undo(Some(("settle", "docs pass".into())));
        let (lines, _) = render(&mut picker, 160, 14);
        assert!(
            lines[13].contains("r rename  U undo settle “docs pass”"),
            "{}",
            lines[13]
        );
        picker.set_undo(Some((
            "snooze",
            "a very long thread title that goes on and on".into(),
        )));
        let (lines, _) = render(&mut picker, 160, 14);
        assert!(
            lines[13].contains("U undo snooze “a very long thread titl…”"),
            "{}",
            lines[13]
        );
    }

    #[test]
    fn a_long_rename_keeps_its_end_and_hints_in_view_at_any_width() {
        for (width, text) in [
            (80, " and also the payment retries that keep timing out END"),
            (60, " 決済の再試行がタイムアウトし続ける問題を修正する終"),
            (48, " with a long tail END"),
        ] {
            let mut picker = picker();
            press(&mut picker, KeyCode::Char('r'));
            for c in text.chars() {
                press(&mut picker, KeyCode::Char(c));
            }
            let (lines, _) = render(&mut picker, width, 14);
            let end = text
                .chars()
                .rev()
                .take(3)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<String>();
            let footer = lines[13].replace(' ', "");
            assert!(
                footer.contains(&end.replace(' ', "")) && footer.contains("esccancel"),
                "{width}: {}",
                lines[13]
            );
        }
    }

    #[test]
    fn an_emoji_rename_keeps_its_hints_in_view() {
        let mut picker = picker();
        press(&mut picker, KeyCode::Char('r'));
        for c in " ❤️❤️❤️❤️❤️❤️❤️❤️❤️❤️❤️❤️❤️❤️❤️❤️❤️❤️❤️❤️ end".chars()
        {
            press(&mut picker, KeyCode::Char(c));
        }
        let (lines, _) = render(&mut picker, 48, 14);
        assert!(
            lines[13].contains("end") && lines[13].contains("esc cancel"),
            "{}",
            lines[13]
        );
    }

    #[test]
    fn an_arabic_rename_keeps_its_hints_in_view() {
        let mut picker = picker();
        press(&mut picker, KeyCode::Char('r'));
        for c in format!(" {} end", "لا".repeat(25)).chars() {
            press(&mut picker, KeyCode::Char(c));
        }
        let (lines, _) = render(&mut picker, 48, 14);
        assert!(lines[13].contains("esc cancel"), "{}", lines[13]);
    }

    #[test]
    fn a_cleared_rename_shows_an_empty_title() {
        let mut picker = picker();
        press(&mut picker, KeyCode::Char('r'));
        picker.key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            NOW,
            &chrono::Utc,
        );
        let (lines, _) = render(&mut picker, 80, 14);
        assert!(
            lines[13].contains("rename: automatic title  enter save"),
            "{}",
            lines[13]
        );
        let (lines, _) = render(&mut picker, 40, 14);
        assert!(
            lines[13].contains("rename: auto…  enter save  esc cancel"),
            "{}",
            lines[13]
        );
    }

    #[test]
    fn a_long_rename_keeps_its_end_in_view() {
        let mut picker = picker();
        press(&mut picker, KeyCode::Char('r'));
        for c in " and also the payment retries that keep timing out".chars() {
            press(&mut picker, KeyCode::Char(c));
        }
        let (lines, _) = render(&mut picker, 80, 14);
        assert!(
            lines[13].contains("keep timing out") && lines[13].contains("esc cancel"),
            "{}",
            lines[13]
        );
    }

    #[test]
    fn narrow_footers_drop_whole_hints_but_keep_the_triage_keys_and_close() {
        let mut picker = picker();
        picker.set_undo(Some(("settle", "docs pass".into())));
        let (lines, _) = render(&mut picker, 80, 14);
        let footer = lines[13].trim_end();
        assert!(
            footer.ends_with("esc/q close")
                && footer.contains("enter focus  s settle  z snooze  u read")
                && !footer.contains("1-9/0")
                && !footer.contains("j/k"),
            "{footer}"
        );
    }

    #[test]
    fn a_narrow_snooze_prompt_shortens_the_title_before_any_preset() {
        let mut picker = picker();
        press(&mut picker, KeyCode::Char('z'));
        let (lines, _) = render(&mut picker, 100, 14);
        assert!(
            lines[13].contains("…”  1 1h") && lines[13].contains("5 next Mon 09:00  esc cancel"),
            "{}",
            lines[13]
        );
        let (lines, _) = render(&mut picker, 80, 14);
        assert!(
            lines[13].contains(" snooze  1 1h") && lines[13].contains("5 next Mon 09:00"),
            "{}",
            lines[13]
        );
    }

    #[test]
    fn a_long_forget_title_is_shortened_so_the_answer_shows() {
        let long = read_closed(&"a very long thread title ".repeat(6));
        let mut picker = Picker::new(listed(&long), None, &BTreeSet::new());
        press(&mut picker, KeyCode::Char('D'));
        let (lines, _) = render(&mut picker, 80, 14);
        assert!(
            lines[13].contains("…”?  y yes  esc cancel"),
            "{}",
            lines[13]
        );
    }

    #[test]
    fn the_rename_prompt_puts_the_cursor_after_the_text() {
        let mut picker = picker();
        press(&mut picker, KeyCode::Char('r'));
        let mut terminal = Terminal::new(TestBackend::new(100, 14)).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut picker, 0, "P", &Preview::Note("")))
            .unwrap();
        let cursor = terminal.get_cursor_position().unwrap();
        assert_eq!((cursor.x, cursor.y), (1 + 9 + 14, 13));
    }

    #[test]
    fn the_selected_row_is_never_dimmed() {
        let fixture = Fixture::new(NOW, &[("p3", "release notes", Status::Idle)])
            .act("p3", Action::ToggleSettle);
        let mut picker = Picker::new(
            listed(&fixture),
            Some("p3"),
            &BTreeSet::from([Section::Settled]),
        );
        let (lines, buffer) = render(&mut picker, 100, 14);
        let y = lines.iter().position(|l| l.contains("release")).unwrap();
        let x = lines[y]
            .find("release")
            .map(|byte| lines[y][..byte].chars().count())
            .unwrap();
        let cell = &buffer[(u16::try_from(x).unwrap(), u16::try_from(y).unwrap())];
        assert!(!cell.modifier.contains(Modifier::DIM));
    }

    #[test]
    fn opening_a_section_leaves_the_columns_where_they_were() {
        let fixture = Fixture::new(
            NOW,
            &[
                ("p1", "api refactor", Status::Idle),
                ("p4", "bench run", Status::Idle),
            ],
        )
        .act("p4", Action::Snooze(NOW + 2 * 3_600));
        let list = listed(&fixture);
        assert_eq!(list[1].status, "snoozed · 2h · stays open");
        let (collapsed, _) = render(
            &mut Picker::new(list.clone(), None, &BTreeSet::new()),
            100,
            14,
        );
        let (expanded, _) = render(
            &mut Picker::new(list, None, &BTreeSet::from([Section::Snoozed])),
            100,
            14,
        );
        assert_eq!(collapsed[4], expanded[4]);
        assert_eq!(collapsed[6], expanded[6]);
    }

    #[test]
    fn the_rules_count_what_is_beyond_the_screen_both_ways() {
        let mut picker = Picker::new(idle(12), None, &BTreeSet::new());
        let (lines, _) = render(&mut picker, 100, 12);
        assert!(lines[10].contains("↓ 8 more"), "{}", lines[10]);
        assert!(!lines[5].contains("more"), "{}", lines[5]);
        press(&mut picker, KeyCode::Char('k'));
        let (lines, _) = render(&mut picker, 100, 12);
        assert!(lines[5].contains("↑ 8 more"), "{}", lines[5]);
        assert!(!lines[10].contains("more"), "{}", lines[10]);
    }

    #[test]
    fn long_titles_end_in_an_ellipsis_and_keep_the_focus_mark() {
        let title = "a very long thread title that keeps going ".repeat(3);
        let mut long = listed(&Fixture::new(NOW, &[("p1", &title, Status::Idle)]));
        long[0].focused = true;
        let mut picker = Picker::new(long, None, &BTreeSet::new());
        let (lines, _) = render(&mut picker, 80, 14);
        assert!(lines[6].contains("… (focused)"), "{}", lines[6]);
    }

    #[test]
    fn narrow_popups_give_the_title_room_before_hidden_statuses() {
        let fixture = Fixture::new(
            NOW,
            &[
                ("p1", "migrate auth to OAuth", Status::Working),
                ("p4", "bench run", Status::Idle),
            ],
        )
        .act("p1", Action::TogglePin)
        .act("p4", Action::Snooze(NOW + 3 * 3_600));
        let mut list = listed(&fixture);
        assert_eq!(
            [list[0].status.as_str(), list[1].status.as_str()],
            ["working 1m", "snoozed · 3h · stays open"]
        );
        list[0].focused = true;
        "mobile · api".clone_into(&mut list[1].location);
        let mut picker = Picker::new(list, None, &BTreeSet::new());
        let (lines, _) = render(&mut picker, 79, 14);
        assert!(
            lines[6].contains("migrate auth to OAuth (focused)"),
            "{}",
            lines[6]
        );
        let mut picker = Picker::new(
            picker.items().to_vec(),
            None,
            &BTreeSet::from([Section::Snoozed]),
        );
        let (lines, _) = render(&mut picker, 79, 14);
        assert!(lines[8].contains("snoozed · stays open"), "{}", lines[8]);
    }

    #[test]
    fn the_rules_count_threads_not_rows() {
        let mut fixture = Fixture::new(
            NOW,
            &[
                ("p1", "api refactor", Status::Idle),
                ("p9", "bench run", Status::Idle),
                ("p2", "old 2", Status::Idle),
                ("p3", "old 3", Status::Idle),
                ("p4", "old 4", Status::Idle),
                ("p5", "old 5", Status::Idle),
            ],
        )
        .act("p9", Action::Snooze(NOW + 2 * 3_600));
        for pane in ["p2", "p3", "p4", "p5"] {
            fixture = fixture.act(pane, Action::ToggleSettle);
        }
        let mut list = with_statuses(
            listed(&fixture),
            &[
                "idle",
                "snoozed · 2h",
                "settled",
                "settled",
                "settled",
                "settled",
            ],
        );
        list[0].focused = true;
        let mut picker = Picker::new(list, Some("p1"), &BTreeSet::new());
        let (lines, _) = render(&mut picker, 100, 10);
        assert!(lines[8].contains("↓ 4 more"), "{lines:#?}");
        press(&mut picker, KeyCode::Char('j'));
        press(&mut picker, KeyCode::Char('j'));
        let (lines, _) = render(&mut picker, 100, 9);
        assert!(
            lines[6].contains("settled · 4") && lines[5].contains("↑ 2 more"),
            "{lines:#?}"
        );
    }

    #[test]
    fn a_cut_search_keeps_whole_graphemes() {
        assert_eq!(tail("xye\u{301}z", 3), "…e\u{301}z");
        assert_eq!(tail("xye\u{301}z", 2), "…z");
        assert_eq!(ellipsize("snoozed · 2h", 10), "snoozed…");
    }

    #[test]
    fn statuses_drop_their_countdown_before_their_state() {
        assert_eq!(
            fit_status("snoozed · 2h · stays open", 20),
            "snoozed · stays open"
        );
        let cut = fit_status("snoozed → tmrw 09:00 · stays open", 24);
        assert!(
            cut.starts_with("snoozed") && cut.ends_with("… · stays open"),
            "{cut}"
        );
        assert_eq!(fit_status("blocked 3m", 20), "blocked 3m");
    }

    #[test]
    fn the_no_match_hint_follows_the_mode() {
        let mut picker = picker();
        press(&mut picker, KeyCode::Char('/'));
        press(&mut picker, KeyCode::Char('x'));
        press(&mut picker, KeyCode::Char('q'));
        let (lines, _) = render(&mut picker, 100, 14);
        assert!(lines.iter().any(|l| l.contains("^u clears the search")));
        assert!(
            !lines[13].contains("enter") && !lines[13].contains("^j/^k"),
            "{}",
            lines[13]
        );
        press(&mut picker, KeyCode::Esc);
        let (lines, _) = render(&mut picker, 100, 14);
        assert!(lines.iter().any(|l| l.contains("esc clears the search")));
    }

    #[test]
    fn rows_show_the_status_triage_projects() {
        let fixture = Fixture::new(
            NOW,
            &[
                ("p1", "api refactor", Status::Blocked),
                ("p2", "old spike", Status::Idle),
                ("p3", "release notes", Status::Idle),
                ("p4", "bench run", Status::Idle),
            ],
        )
        .act("p2", Action::ToggleUnread)
        .close("p2")
        .act("p3", Action::ToggleSettle)
        .act("p4", Action::Snooze(NOW + 3_600));
        let open = BTreeSet::from([Section::Snoozed, Section::Settled]);
        let mut picker = Picker::new(listed(&fixture), None, &open);
        let (lines, buffer) = render(&mut picker, 100, 14);
        let shown = |label: &str| lines.iter().position(|l| l.contains(label)).unwrap();
        for (label, status) in [
            ("api refactor", "blocked 1m"),
            ("old spike", "unread · closed"),
            ("bench run", "snoozed · 1h · stays open"),
            ("release notes", "settled · stays open"),
        ] {
            let line = &lines[shown(label)];
            assert!(line.trim_end().ends_with(status), "{line}");
        }
        let y = shown("old spike");
        let x = lines[y].find("old spike").unwrap();
        let x = u16::try_from(lines[y][..x].chars().count()).unwrap();
        assert!(
            buffer[(x, u16::try_from(y).unwrap())]
                .modifier
                .contains(Modifier::BOLD),
            "a closed thread with unseen results still needs you"
        );
    }

    #[test]
    fn threads_that_need_you_have_bold_titles() {
        let (lines, buffer) = render(&mut picker(), 100, 14);
        let at = |y: usize, word: &str| {
            let x = lines[y]
                .find(word)
                .map(|byte| lines[y][..byte].chars().count())
                .unwrap();
            buffer[(u16::try_from(x).unwrap(), u16::try_from(y).unwrap())].modifier
        };
        assert!(at(7, "fix flaky").contains(Modifier::BOLD));
        assert!(!at(6, "api refactor").contains(Modifier::BOLD));
    }

    #[test]
    fn the_rename_prompt_shows_the_title_being_typed() {
        let mut picker = picker();
        press(&mut picker, KeyCode::Char('r'));
        let (lines, _) = render(&mut picker, 120, 14);
        assert!(
            lines[13].contains("rename: fix flaky test")
                && lines[13].contains("enter save  esc cancel"),
            "{}",
            lines[13]
        );
    }

    #[test]
    fn a_t3_row_shows_its_state_and_offers_only_opening_it_in_t3() {
        let snapshot = crate::t3::Snapshot {
            environment_id: "env".into(),
            projects: std::collections::BTreeMap::from([("p".into(), "bball-lab".into())]),
            threads: vec![crate::t3::T3Thread {
                id: "t1".into(),
                project_id: "p".into(),
                title: "measure ride home".into(),
                status: "completed".into(),
                provider: "codex".into(),
                settled: false,
                snoozed_until: None,
                pinned: false,
                unseen: true,
                updated_at: NOW - 120,
            }],
        };
        let mut picker = Picker::new(crate::t3::items(&snapshot, NOW), None, &BTreeSet::new());
        let (lines, _) = render(&mut picker, 100, 10);
        let row = &lines[6];
        assert!(
            row.contains("●")
                && row.contains("measure ride home")
                && row.contains("bball-lab")
                && row.contains("t3 codex")
                && row.contains("done 2m"),
            "{row}"
        );
        assert!(!row.contains("◌") && !row.contains("closed"), "{row}");
        let footer = &lines[9];
        assert!(
            footer.contains("enter open in T3") && footer.contains("s settle  z snooze  p pin"),
            "{footer}"
        );
        for hint in ["u ", "rename", "forget"] {
            assert!(!footer.contains(hint), "{hint} in {footer}");
        }
    }

    #[test]
    fn a_notice_that_arrives_during_a_prompt_waits_for_the_prompt_to_close() {
        let mut picker = picker();
        press(&mut picker, KeyCode::Char('z'));
        picker.inform("done in T3".into());
        press(&mut picker, KeyCode::Char('x'));
        let (lines, _) = render(&mut picker, 120, 14);
        assert!(
            lines[13].contains("snooze “fix flaky test”"),
            "{}",
            lines[13]
        );
        press(&mut picker, KeyCode::Esc);
        let (lines, _) = render(&mut picker, 120, 14);
        assert!(lines[13].contains("done in T3"), "{}", lines[13]);
        press(&mut picker, KeyCode::Char('j'));
        let (lines, _) = render(&mut picker, 120, 14);
        assert!(!lines[13].contains("done in T3"), "{}", lines[13]);
    }
}
