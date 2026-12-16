use std::{
   collections::{
      BTreeMap,
      BTreeSet,
      HashMap,
      HashSet,
   },
   error::Error,
   io,
   mem,
   sync::mpsc::{
      self,
      Receiver,
      TryRecvError,
   },
   thread,
   time::{
      Duration,
      Instant,
   },
};

use crossterm::{
   event::{
      self,
      Event,
      KeyCode,
      KeyEvent,
      KeyEventKind,
      KeyModifiers,
   },
   execute,
   terminal::{
      EnterAlternateScreen,
      LeaveAlternateScreen,
      disable_raw_mode,
      enable_raw_mode,
   },
};
use ratatui::{
   Frame,
   Terminal,
   backend::CrosstermBackend,
   layout::{
      Constraint,
      Direction,
      Layout,
      Rect,
   },
   style::{
      Color,
      Modifier,
      Style,
   },
   text::{
      Line,
      Span,
   },
   widgets::{
      Block,
      Borders,
      Clear,
      List,
      ListItem,
      ListState,
      Paragraph,
      Wrap,
   },
};

use crate::{
   clipboard::{
      self,
      Copied,
   },
   hrfsize::{
      SizeUnits,
      pretty_percent,
      pretty_size,
   },
   index::InvertedIndex,
   roots::{
      self,
      Holder,
      Root,
      Scan,
   },
   stats::{
      PathStats,
      dominator_chain,
      fmt_immediate_parents,
      shortest_path_to,
      why_depends,
   },
   store::{
      NodeId,
      StoreEnv,
      StoreError,
      StorePath,
   },
};

const HIGHLIGHT_DURATION: Duration = Duration::from_millis(500);
const YANK_FEEDBACK_DURATION: Duration = Duration::from_millis(1500);
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const MODAL_PAGE_SIZE: usize = 10;
/// Minimum label width before dropping the secondary size.
const MIN_LABEL: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortOrder {
   Alphabetical,
   ClosureSize,
   RetainedSize,
}

impl SortOrder {
   const fn next(self) -> Self {
      match self {
         Self::Alphabetical => Self::ClosureSize,
         Self::ClosureSize => Self::RetainedSize,
         Self::RetainedSize => Self::Alphabetical,
      }
   }
}

/// A profile generation loaded via `--profile`.
pub struct Generation {
   pub path:    String,
   pub number:  u64,
   pub current: bool,
}

/// Maximum space `nix-collect-garbage -d` can free.
#[derive(Clone, Copy)]
struct Cleanup {
   current: u64,
   freed:   u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
   References,
   Retained,
}

impl View {
   const fn other(self) -> Self {
      match self {
         Self::References => Self::Retained,
         Self::Retained => Self::References,
      }
   }

   const fn title(self) -> &'static str {
      match self {
         Self::References => " References ",
         Self::Retained => " Retained ",
      }
   }
}

/// Background task polled by the UI loop.
enum Pending<T> {
   Running(Receiver<T>),
   Done(T),
   Crashed,
}

impl<T: Send + 'static> Pending<T> {
   fn spawn<F>(work: F) -> Self
   where
      F: FnOnce() -> T + Send + 'static,
   {
      let (sender, receiver) = mpsc::channel();
      thread::spawn(move || {
         let _ = sender.send(work());
      });
      Self::Running(receiver)
   }

   /// Poll for completion, returning `true` if the state changed.
   fn poll(&mut self) -> bool {
      let Self::Running(receiver) = self else {
         return false;
      };
      match receiver.try_recv() {
         Ok(value) => *self = Self::Done(value),
         Err(TryRecvError::Disconnected) => *self = Self::Crashed,
         Err(TryRecvError::Empty) => return false,
      }
      true
   }
}

/// GC root sources from the startup scan and the on-demand daemon query.
struct RootSources {
   scan:   Pending<Scan>,
   daemon: Option<Pending<Result<Vec<Root>, StoreError>>>,
}

#[derive(Debug)]
struct Pane {
   items: Vec<NodeId>,
   state: ListState,
}

impl Pane {
   fn empty() -> Self {
      Self {
         items: Vec::new(),
         state: ListState::default(),
      }
   }

   fn from_items(items: Vec<NodeId>, selected: Option<usize>) -> Self {
      let mut state = ListState::default();
      if !items.is_empty() {
         state.select(Some(selected.unwrap_or(0).min(items.len() - 1)));
      }
      Self { items, state }
   }

   fn selected(&self) -> Option<NodeId> {
      let i = self.state.selected()?;
      self.items.get(i).copied()
   }

   fn move_down(&mut self) {
      if self.items.is_empty() {
         return;
      }
      let new = self
         .state
         .selected()
         .map_or(0, |i| (i + 1).min(self.items.len() - 1));
      self.state.select(Some(new));
   }

   fn move_up(&mut self) {
      if self.items.is_empty() {
         return;
      }
      let new = self.state.selected().map_or(0, |i| i.saturating_sub(1));
      self.state.select(Some(new));
   }

   fn move_page_down(&mut self, page: usize) {
      if self.items.is_empty() {
         return;
      }
      let new = self
         .state
         .selected()
         .map_or(0, |i| (i + page.max(1)).min(self.items.len() - 1));
      self.state.select(Some(new));
   }

   fn move_page_up(&mut self, page: usize) {
      if self.items.is_empty() {
         return;
      }
      let new = self
         .state
         .selected()
         .map_or(0, |i| i.saturating_sub(page.max(1)));
      self.state.select(Some(new));
   }
}

enum Modal {
   Notice {
      title: String,
      body:  String,
   },
   WhyDepends {
      paths:    Vec<Vec<NodeId>>,
      state:    ListState,
      h_scroll: u16,
   },
   Search {
      left:    String,
      right:   String,
      results: Vec<NodeId>,
      state:   ListState,
   },
   Roots {
      subject: NodeId,
      title:   String,
      lines:   Vec<String>,
      state:   ListState,
   },
}

pub struct App {
   env:             StoreEnv<PathStats>,
   index:           InvertedIndex<NodeId>,
   prev:            Pane,
   curr:            Pane,
   next:            Pane,
   parents:         Vec<Pane>,
   modal:           Option<Modal>,
   view:            View,
   labels:          HashMap<NodeId, String>,
   cleanup:         Option<Cleanup>,
   roots:           Option<RootSources>,
   retained_roots:  Vec<NodeId>,
   total_size:      u64,
   sort_order:      SortOrder,
   other_sort:      SortOrder,
   sort_changed_at: Option<Instant>,
   yanked:          Option<(Instant, String)>,
   last_page_size:  usize,
   units:           SizeUnits,
}

impl App {
   #[must_use = "creates the TUI application state"]
   pub fn new(
      env: StoreEnv<PathStats>,
      units: SizeUnits,
      generations: &[Generation],
      local_store: bool,
   ) -> Self {
      let root_sources = local_store.then(|| {
         let store = env.store.clone();
         RootSources {
            scan:   Pending::spawn(move || roots::scan(&store)),
            daemon: None,
         }
      });

      let roots = env
         .roots
         .iter()
         .map(|&id| {
            let path = env.get(id).name.to_path(&env.store);
            (
               id,
               generations
                  .iter()
                  .filter(|generation| generation.path == path)
                  .max_by_key(|generation| (generation.current, generation.number)),
            )
         })
         .collect::<Vec<_>>();
      let labels = roots
         .iter()
         .filter_map(|&(id, found)| {
            let generation = found?;
            let current = if generation.current { " (current)" } else { "" };
            Some((id, format!("#{}{current}", generation.number)))
         })
         .collect();

      let current_root = roots
         .iter()
         .find_map(|&(_, found)| found.filter(|g| g.current));
      let cleanup = current_root.map(|current| {
         let mut old_roots = Vec::new();
         let mut kept_roots = Vec::new();
         for &(id, found) in &roots {
            if found.is_some_and(|g| !g.current) {
               old_roots.push(id);
            } else {
               kept_roots.push(id);
            }
         }

         let old = env.reachable(&old_roots);
         let kept = env.reachable(&kept_roots);
         let freed = env
            .all()
            .zip(old.iter().zip(&kept))
            .filter(|&(_, (&is_old, &is_kept))| is_old && !is_kept)
            .map(|(sp, _)| sp.size)
            .sum();
         Cleanup {
            current: current.number,
            freed,
         }
      });

      let mut idx = InvertedIndex::<NodeId>::new();
      for (id, sp) in env.enumerate() {
         idx.insert(sp.name.name.clone(), id);
      }

      let default_sort = SortOrder::ClosureSize;
      let sorted_roots = sort_ids(&env, &env.roots, default_sort);
      let retained_roots = env
         .enumerate()
         .filter(|(_, sp)| sp.payload.dominator.is_none())
         .map(|(id, _)| id)
         .collect();
      let total_size = env.all().map(|sp| sp.size).sum();

      let curr = Pane::from_items(sorted_roots, Some(0));
      let mut app = Self {
         env,
         index: idx,
         prev: Pane::empty(),
         curr,
         next: Pane::empty(),
         parents: Vec::new(),
         modal: None,
         view: View::References,
         labels,
         cleanup,
         roots: root_sources,
         retained_roots,
         total_size,
         sort_order: default_sort,
         other_sort: SortOrder::RetainedSize,
         sort_changed_at: None,
         yanked: None,
         last_page_size: 10,
         units,
      };
      app.repopulate_next();
      app
   }

   fn selected_path(&self) -> Option<&StorePath<PathStats>> {
      self.curr.selected().map(|id| self.env.get(id))
   }

   fn selected_id(&self) -> Option<NodeId> {
      self.curr.selected()
   }

   fn selected_route(&self) -> Vec<NodeId> {
      let mut out = Vec::new();
      for p in &self.parents {
         if let Some(id) = p.selected() {
            out.push(id);
         }
      }
      if let Some(id) = self.prev.selected() {
         out.push(id);
      }
      if let Some(id) = self.curr.selected() {
         out.push(id);
      }
      out
   }

   fn children(&self, id: NodeId) -> &[NodeId] {
      let sp = self.env.get(id);
      match self.view {
         View::References => &sp.refs,
         View::Retained => &sp.payload.dominated,
      }
   }

   fn top_level(&self) -> &[NodeId] {
      match self.view {
         View::References => &self.env.roots,
         View::Retained => &self.retained_roots,
      }
   }

   fn route_to(&self, id: NodeId) -> Vec<NodeId> {
      match self.view {
         View::References => shortest_path_to(&self.env, id),
         View::Retained => dominator_chain(&self.env, id),
      }
   }

   fn set_view(&mut self, view: View) {
      if self.view != view {
         self.view = view;
         mem::swap(&mut self.sort_order, &mut self.other_sort);
      }
   }

   fn toggle_view(&mut self) {
      let selected = self.selected_id();
      self.set_view(self.view.other());
      match selected.map(|id| self.route_to(id)) {
         Some(route) if !route.is_empty() => self.select_route(route),
         _ => {
            let sorted = sort_ids(&self.env, self.top_level(), self.sort_order);
            self.parents = Vec::new();
            self.prev = Pane::empty();
            self.curr = Pane::from_items(sorted, Some(0));
            self.repopulate_next();
         },
      }
   }

   fn repopulate_next(&mut self) {
      let Some(id) = self.curr.selected() else {
         self.next = Pane::empty();
         return;
      };
      let sorted = sort_ids(&self.env, self.children(id), self.sort_order);
      self.next = Pane::from_items(sorted, Some(0));
   }

   fn move_right(&mut self) {
      if self.next.items.is_empty() {
         return;
      }
      let new_curr = mem::replace(&mut self.next, Pane::empty());
      let new_prev = mem::replace(&mut self.curr, new_curr);
      let old_prev = mem::replace(&mut self.prev, new_prev);
      self.parents.push(old_prev);
      self.repopulate_next();
   }

   fn move_left(&mut self) {
      let Some(parent) = self.parents.pop() else {
         return;
      };
      let new_next = mem::replace(&mut self.curr, mem::replace(&mut self.prev, parent));
      self.next = new_next;
   }

   fn cycle_sort(&mut self) {
      self.sort_order = match (self.view, self.sort_order.next()) {
         (View::Retained, SortOrder::ClosureSize) => SortOrder::RetainedSize,
         (_, next) => next,
      };
      self.sort_changed_at = Some(Instant::now());
      let so = self.sort_order;
      sort_pane_in_place(&self.env, &mut self.curr, so);
      sort_pane_in_place(&self.env, &mut self.next, so);
      sort_pane_in_place(&self.env, &mut self.prev, so);
      for p in &mut self.parents {
         sort_pane_in_place(&self.env, p, so);
      }
   }

   fn highlight_active(&self) -> bool {
      self
         .sort_changed_at
         .is_some_and(|t| t.elapsed() < HIGHLIGHT_DURATION)
   }

   fn yank_message(&self) -> Option<&str> {
      let (t, message) = self.yanked.as_ref()?;
      (t.elapsed() < YANK_FEEDBACK_DURATION).then_some(message.as_str())
   }

   fn yank_selected(&mut self) {
      let Some(sp) = self.selected_path() else {
         return;
      };
      let path = sp.name.to_path(&self.env.store);
      match clipboard::copy(&path) {
         Ok(Copied::Confirmed) => {
            self.yanked = Some((Instant::now(), format!("✓ Yanked: {path}")));
         },
         Ok(Copied::Unconfirmed) => {
            let message = format!("Sent to the terminal clipboard over OSC 52: {path}");
            self.yanked = Some((Instant::now(), message));
         },
         Err(failure) => {
            let mut body = String::from("Cannot copy to clipboard:\n");
            let lines = failure
               .tools
               .iter()
               .map(|tool| error_chain(tool))
               .chain([error_chain(&failure)]);
            for line in lines {
               body.push_str("  ");
               body.push_str(&line);
               body.push('\n');
            }
            self.modal = Some(Modal::Notice {
               title: "Error".to_string(),
               body,
            });
         },
      }
   }

   fn open_help(&mut self) {
      self.modal = Some(Modal::Notice {
         title: "Help".to_string(),
         body:  help_text().to_string(),
      });
   }

   fn open_why_depends(&mut self) {
      let Some(selected_id) = self.selected_id() else {
         return;
      };
      let paths = why_depends(&self.env, selected_id);
      if paths.is_empty() {
         return;
      }
      let route = self.selected_route();
      let mut state = ListState::default();
      let initial = paths.iter().position(|p| p == &route).unwrap_or(0);
      state.select(Some(initial.min(paths.len() - 1)));
      self.modal = Some(Modal::WhyDepends {
         paths,
         state,
         h_scroll: 0,
      });
   }

   fn open_roots(&mut self) {
      let Some(subject) = self.selected_id() else {
         return;
      };
      let Some(sources) = &mut self.roots else {
         self.modal = Some(Modal::Notice {
            title: "GC roots".to_string(),
            body:  "GC roots are only known for the local store.".to_string(),
         });
         return;
      };
      if !matches!(
         sources.daemon,
         Some(Pending::Running(_) | Pending::Done(Ok(_)))
      ) {
         let store = self.env.store.clone();
         let wanted = self
            .env
            .all()
            .map(|sp| sp.name.name.clone())
            .collect::<HashSet<String>>();
         sources.daemon = Some(Pending::spawn(move || roots::ask_daemon(&store, &wanted)));
      }

      let (title, lines) = self.roots_listing(subject);
      self.modal = Some(Modal::Roots {
         subject,
         title,
         lines,
         state: ListState::default().with_selected(Some(0)),
      });
   }

   /// Poll background GC root scans, returning `true` if the modal changed.
   #[expect(
      clippy::rest_pattern_accessible_field,
      reason = "conflicts with unneeded_field_pattern"
   )]
   fn poll_roots(&mut self) -> bool {
      let Some(sources) = &mut self.roots else {
         return false;
      };
      let scanned = sources.scan.poll();
      let asked = sources.daemon.as_mut().is_some_and(Pending::poll);
      if !(scanned || asked) {
         return false;
      }
      let Some(Modal::Roots { subject, .. }) = self.modal else {
         return false;
      };
      let (title, lines) = self.roots_listing(subject);
      if let Some(Modal::Roots {
         title: shown_title,
         lines: shown_lines,
         state,
         ..
      }) = &mut self.modal
      {
         state.select(if lines.is_empty() {
            None
         } else {
            state.selected().map(|i| i.min(lines.len() - 1))
         });
         *shown_title = title;
         *shown_lines = lines;
      }
      true
   }

   /// Build the title and rows for the GC roots modal.
   fn roots_listing(&self, subject: NodeId) -> (String, Vec<String>) {
      let short = self.env.get(subject).name.short();
      let Some(sources) = &self.roots else {
         return (format!(" GC roots of {short} "), Vec::new());
      };

      let mut notes = Vec::new();
      let found = match (&sources.daemon, &sources.scan) {
         (Some(Pending::Done(Ok(all))), _) => Some(all.as_slice()),
         (_, Pending::Done(scan)) => {
            if scan.hidden_processes > 0 {
               notes.push(format!(
                  "{} processes of other users are hidden.",
                  scan.hidden_processes
               ));
            }
            if scan.hidden_links > 0 {
               notes.push(format!(
                  "{} links point into directories this user cannot read.",
                  scan.hidden_links
               ));
            }
            for (dir, cause) in &scan.unreadable {
               notes.push(format!("Cannot list {}: {cause}", dir.display()));
            }
            Some(scan.roots.as_slice())
         },
         (_, Pending::Running(_)) => {
            notes.push("Scanning gcroots and /proc…".to_string());
            None
         },
         (_, Pending::Crashed) => {
            notes.push("The gcroots and /proc scan crashed.".to_string());
            None
         },
      };
      match &sources.daemon {
         Some(Pending::Running(_)) => {
            notes.push("Asking nix-store --gc --print-roots for the full list…".to_string());
         },
         Some(Pending::Done(Err(failure))) => notes.push(error_chain(failure)),
         Some(Pending::Crashed) => notes.push("nix-store --gc --print-roots crashed.".to_string()),
         Some(Pending::Done(Ok(_))) | None => {},
      }

      let mut keeps = vec![false; self.env.paths.len()];
      let mut stack = vec![subject];
      while let Some(id) = stack.pop() {
         if !keeps[id] {
            keeps[id] = true;
            stack.extend(&self.env.get(id).payload.immediate_parents);
         }
      }
      let ids = self
         .env
         .enumerate()
         .map(|(id, sp)| (sp.name.name.as_str(), id))
         .collect::<HashMap<&str, NodeId>>();

      let mut lines = Vec::new();
      let mut processes = BTreeMap::<Option<&str>, BTreeSet<u32>>::new();
      let mut censored = 0_usize;
      for root in found.unwrap_or_default() {
         let Some(&target) = ids.get(root.target.as_str()).filter(|&&id| keeps[id]) else {
            continue;
         };
         match &root.holder {
            Holder::Link(link) if target == subject => lines.push(link.display().to_string()),
            Holder::Link(link) => {
               let via = self.env.get(target).name.short();
               lines.push(format!("{} → {via}", link.display()));
            },
            Holder::Process { command, pid } => {
               processes
                  .entry(command.as_deref())
                  .or_default()
                  .insert(*pid);
            },
            Holder::Censored(_) => censored += 1,
         }
      }

      let title = if found.is_some() {
         format!(
            " GC roots of {short}: {} links, {} programs ",
            lines.len(),
            processes.len()
         )
      } else {
         format!(" GC roots of {short} ")
      };
      for (command, pids) in processes {
         let listed = pids.iter().map(u32::to_string).collect::<Vec<_>>();
         lines.push(format!(
            "{} (pid {})",
            command.unwrap_or("unknown process"),
            listed.join(", ")
         ));
      }
      if censored > 0 {
         lines.push(format!("{censored} roots the daemon does not name."));
      }
      if found.is_some() && lines.is_empty() {
         lines.push("No root in the loaded closure reaches this path.".to_string());
      }
      lines.extend(notes);
      (title, lines)
   }

   fn open_search(&mut self) {
      let results = run_search(&self.index, "");
      let mut state = ListState::default();
      if !results.is_empty() {
         state.select(Some(0));
      }
      self.modal = Some(Modal::Search {
         left: String::new(),
         right: String::new(),
         results,
         state,
      });
   }

   fn select_route(&mut self, route: Vec<NodeId>) {
      if route.is_empty() {
         return;
      }
      let so = self.sort_order;

      let sorted = sort_ids(&self.env, self.top_level(), so);
      let sel = sorted.iter().position(|&id| id == route[0]);
      let mut panes = Vec::<Pane>::with_capacity(route.len());
      panes.push(Pane::from_items(sorted, sel));

      for window in route.windows(2) {
         let (parent, child) = (window[0], window[1]);
         let level = sort_ids(&self.env, self.children(parent), so);
         let level_sel = level.iter().position(|&id| id == child);
         panes.push(Pane::from_items(level, level_sel));
      }

      // Panes are root-first. Last pane = curr; second-to-last = prev; rest =
      // parents. `move_right` pushes the previous (empty) `prev` onto `parents`
      // before replacing it with what was `curr`, so the parents stack always
      // has one empty sentinel below the root pane. We preserve that here so
      // `move_left` can pop back to the root pane.
      let curr = panes.pop().unwrap_or_else(Pane::empty);
      let prev = panes.pop().unwrap_or_else(Pane::empty);
      let mut parents = panes;
      if !parents.is_empty() || !prev.items.is_empty() {
         parents.insert(0, Pane::empty());
      }

      self.parents = parents;
      self.prev = prev;
      self.curr = curr;
      self.repopulate_next();
   }
}

fn compare_ids(
   env: &StoreEnv<PathStats>,
   a: NodeId,
   b: NodeId,
   so: SortOrder,
) -> std::cmp::Ordering {
   let ap = env.get(a);
   let bp = env.get(b);
   match so {
      SortOrder::Alphabetical => {
         ap.name
            .short()
            .to_lowercase()
            .cmp(&bp.name.short().to_lowercase())
      },
      SortOrder::ClosureSize => bp.payload.total_size.cmp(&ap.payload.total_size),
      SortOrder::RetainedSize => bp.payload.retained_size.cmp(&ap.payload.retained_size),
   }
}

fn sort_ids(env: &StoreEnv<PathStats>, ids: &[NodeId], so: SortOrder) -> Vec<NodeId> {
   let mut v = ids.to_vec();
   v.sort_by(|&a, &b| compare_ids(env, a, b, so));
   v
}

fn sort_pane_in_place(env: &StoreEnv<PathStats>, pane: &mut Pane, so: SortOrder) {
   let selected_id = pane.selected();
   pane.items.sort_by(|&a, &b| compare_ids(env, a, b, so));
   let new_sel = selected_id
      .and_then(|s| pane.items.iter().position(|&id| id == s))
      .or(if pane.items.is_empty() { None } else { Some(0) });
   pane.state.select(new_sel);
}

fn run_search(index: &InvertedIndex<NodeId>, needle: &str) -> Vec<NodeId> {
   index.search(needle).into_values().collect()
}

#[must_use = "returns the keybindings help text"]
pub const fn help_text() -> &'static str {
   "hjkl/Arrow Keys : Navigate
w               : Open why-depends modal
/               : Open search modal
s               : Change sort order
r               : Toggle references / retained view
g               : Show GC roots keeping the path alive
y               : Yank selected path to clipboard
?               : Show help
q/Esc           : Quit / close modal"
}

pub fn run(
   env: StoreEnv<PathStats>,
   units: SizeUnits,
   generations: &[Generation],
   local_store: bool,
) -> io::Result<()> {
   enable_raw_mode()?;
   let mut stdout = io::stdout();
   execute!(stdout, EnterAlternateScreen)?;
   let backend = CrosstermBackend::new(stdout);
   let mut terminal = Terminal::new(backend)?;

   let result = run_app(
      &mut terminal,
      App::new(env, units, generations, local_store),
   );

   disable_raw_mode()?;
   execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
   terminal.show_cursor()?;
   result
}

fn run_app(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>, mut app: App) -> io::Result<()> {
   let mut dirty = true;
   loop {
      // Keep redrawing while timed status messages are active so they clear on
      // expiry.
      let timed = app.highlight_active() || app.yank_message().is_some();
      if dirty {
         terminal.draw(|f| draw(f, &mut app))?;
      }
      dirty = timed || app.poll_roots();
      if event::poll(POLL_INTERVAL)? {
         dirty = true;
         match event::read()? {
            Event::Key(k)
               if (k.kind == KeyEventKind::Press || k.kind == KeyEventKind::Repeat)
                  && handle_key(&mut app, k) =>
            {
               break;
            },
            _ => {},
         }
      }
   }
   Ok(())
}

fn handle_key(app: &mut App, key: KeyEvent) -> bool {
   if app.modal.is_some() {
      return handle_modal_key(app, key);
   }

   match key.code {
      KeyCode::Char('q') | KeyCode::Esc => return true,
      KeyCode::Char('?') => app.open_help(),
      KeyCode::Char('w') => app.open_why_depends(),
      KeyCode::Char('/') => app.open_search(),
      KeyCode::Char('g') => app.open_roots(),
      KeyCode::Char('y') => app.yank_selected(),
      KeyCode::Char('s') => app.cycle_sort(),
      KeyCode::Char('r') => app.toggle_view(),
      KeyCode::Char('h') | KeyCode::Left => app.move_left(),
      KeyCode::Char('j') | KeyCode::Down | KeyCode::Tab => {
         app.curr.move_down();
         app.repopulate_next();
      },
      KeyCode::Char('k') | KeyCode::Up | KeyCode::BackTab => {
         app.curr.move_up();
         app.repopulate_next();
      },
      KeyCode::Char('l') | KeyCode::Right => app.move_right(),
      KeyCode::PageDown => {
         let p = app.last_page_size;
         app.curr.move_page_down(p);
         app.repopulate_next();
      },
      KeyCode::PageUp => {
         let p = app.last_page_size;
         app.curr.move_page_up(p);
         app.repopulate_next();
      },
      KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => return true,
      _ => {},
   }
   false
}

fn handle_modal_key(app: &mut App, key: KeyEvent) -> bool {
   let Some(modal) = app.modal.take() else {
      return false;
   };
   match modal {
      Modal::Notice { title, body } => {
         match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {},
            _ => app.modal = Some(Modal::Notice { title, body }),
         }
      },
      Modal::WhyDepends {
         paths,
         mut state,
         mut h_scroll,
      } => {
         match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {},
            KeyCode::Char('j') | KeyCode::Down | KeyCode::Tab => {
               move_list_down(&mut state, paths.len());
               app.modal = Some(Modal::WhyDepends {
                  paths,
                  state,
                  h_scroll,
               });
            },
            KeyCode::Char('k') | KeyCode::Up | KeyCode::BackTab => {
               move_list_up(&mut state);
               app.modal = Some(Modal::WhyDepends {
                  paths,
                  state,
                  h_scroll,
               });
            },
            KeyCode::Char('h') | KeyCode::Left => {
               h_scroll = h_scroll.saturating_sub(1);
               app.modal = Some(Modal::WhyDepends {
                  paths,
                  state,
                  h_scroll,
               });
            },
            KeyCode::Char('l') | KeyCode::Right => {
               h_scroll = h_scroll.saturating_add(1);
               app.modal = Some(Modal::WhyDepends {
                  paths,
                  state,
                  h_scroll,
               });
            },
            KeyCode::Home => {
               h_scroll = 0;
               app.modal = Some(Modal::WhyDepends {
                  paths,
                  state,
                  h_scroll,
               });
            },
            KeyCode::End => {
               if let Some(idx) = state.selected()
                  && let Some(p) = paths.get(idx)
               {
                  h_scroll = u16::try_from(path_display_len(&app.env, p)).unwrap_or(u16::MAX);
               }
               app.modal = Some(Modal::WhyDepends {
                  paths,
                  state,
                  h_scroll,
               });
            },
            KeyCode::PageDown => {
               for _ in 0..MODAL_PAGE_SIZE {
                  move_list_down(&mut state, paths.len());
               }
               app.modal = Some(Modal::WhyDepends {
                  paths,
                  state,
                  h_scroll,
               });
            },
            KeyCode::PageUp => {
               for _ in 0..MODAL_PAGE_SIZE {
                  move_list_up(&mut state);
               }
               app.modal = Some(Modal::WhyDepends {
                  paths,
                  state,
                  h_scroll,
               });
            },
            KeyCode::Enter => {
               if let Some(idx) = state.selected()
                  && let Some(path) = paths.get(idx).cloned()
               {
                  app.set_view(View::References);
                  app.select_route(path);
               }
            },
            _ => {
               app.modal = Some(Modal::WhyDepends {
                  paths,
                  state,
                  h_scroll,
               });
            },
         }
      },
      Modal::Roots {
         subject,
         title,
         lines,
         mut state,
      } => {
         match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return false,
            KeyCode::Char('j') | KeyCode::Down | KeyCode::Tab => {
               move_list_down(&mut state, lines.len());
            },
            KeyCode::Char('k') | KeyCode::Up | KeyCode::BackTab => move_list_up(&mut state),
            KeyCode::PageDown => {
               for _ in 0..MODAL_PAGE_SIZE {
                  move_list_down(&mut state, lines.len());
               }
            },
            KeyCode::PageUp => {
               for _ in 0..MODAL_PAGE_SIZE {
                  move_list_up(&mut state);
               }
            },
            _ => {},
         }
         app.modal = Some(Modal::Roots {
            subject,
            title,
            lines,
            state,
         });
      },
      Modal::Search {
         mut left,
         mut right,
         mut results,
         mut state,
      } => {
         match key.code {
            KeyCode::Esc => {},
            KeyCode::Down | KeyCode::Tab => {
               move_list_down(&mut state, results.len());
               app.modal = Some(Modal::Search {
                  left,
                  right,
                  results,
                  state,
               });
            },
            KeyCode::Up | KeyCode::BackTab => {
               move_list_up(&mut state);
               app.modal = Some(Modal::Search {
                  left,
                  right,
                  results,
                  state,
               });
            },
            KeyCode::Left => {
               if let Some(c) = left.pop() {
                  right.insert(0, c);
               }
               app.modal = Some(Modal::Search {
                  left,
                  right,
                  results,
                  state,
               });
            },
            KeyCode::Right => {
               if !right.is_empty() {
                  let c = right.remove(0);
                  left.push(c);
               }
               app.modal = Some(Modal::Search {
                  left,
                  right,
                  results,
                  state,
               });
            },
            KeyCode::Char(c) if is_search_char(c) => {
               left.push(c);
               let needle = format!("{left}{right}");
               results = run_search(&app.index, &needle);
               state = ListState::default();
               if !results.is_empty() {
                  state.select(Some(0));
               }
               app.modal = Some(Modal::Search {
                  left,
                  right,
                  results,
                  state,
               });
            },
            KeyCode::Backspace => {
               left.pop();
               let needle = format!("{left}{right}");
               results = run_search(&app.index, &needle);
               state = ListState::default();
               if !results.is_empty() {
                  state.select(Some(0));
               }
               app.modal = Some(Modal::Search {
                  left,
                  right,
                  results,
                  state,
               });
            },
            KeyCode::Enter => {
               if let Some(idx) = state.selected()
                  && let Some(&id) = results.get(idx)
               {
                  let route = app.route_to(id);
                  app.select_route(route);
               }
            },
            _ => {
               app.modal = Some(Modal::Search {
                  left,
                  right,
                  results,
                  state,
               });
            },
         }
      },
   }
   false
}

/// Format `error` and its source chain.
fn error_chain(error: &dyn Error) -> String {
   let mut line = error.to_string();
   let mut source = error.source();
   while let Some(cause) = source {
      line.push_str(": ");
      line.push_str(&cause.to_string());
      source = cause.source();
   }
   line
}

fn move_list_down(state: &mut ListState, len: usize) {
   if len == 0 {
      return;
   }
   let new = state.selected().map_or(0, |i| (i + 1).min(len - 1));
   state.select(Some(new));
}

fn move_list_up(state: &mut ListState) {
   let new = state.selected().map_or(0, |i| i.saturating_sub(1));
   state.select(Some(new));
}

const fn is_search_char(c: char) -> bool {
   c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.' | '=' | '?' | '_')
}

fn path_display_len(env: &StoreEnv<PathStats>, path: &[NodeId]) -> usize {
   let mut total = 0;
   for (i, &id) in path.iter().enumerate() {
      total += env.get(id).name.short().chars().count();
      if i + 1 < path.len() {
         total += 3; // " → " — visually 3 columns
      }
   }
   total
}

fn draw(f: &mut Frame, app: &mut App) {
   let area = f.area();
   let chunks = Layout::default()
      .direction(Direction::Vertical)
      .constraints([Constraint::Min(3), Constraint::Length(5)])
      .split(area);

   draw_panes(f, chunks[0], app);
   draw_info(f, chunks[1], app);

   if let Some(modal) = app.modal.as_mut() {
      let ctx = RenderCtx {
         env:        &app.env,
         labels:     &app.labels,
         units:      app.units,
         view:       app.view,
         sort_order: app.sort_order,
         total_size: app.total_size,
      };
      draw_modal(f, area, ctx, modal);
   }
}

fn draw_panes(f: &mut Frame, area: Rect, app: &mut App) {
   let mut block = Block::default()
      .borders(Borders::ALL)
      .title(app.view.title());
   if let Some(cleanup) = app.cleanup {
      block = block.title_top(
         Line::from(format!(
            " Deleting all but #{} frees at most {} ",
            cleanup.current,
            pretty_size(cleanup.freed, app.units)
         ))
         .right_aligned(),
      );
   }
   let inner = block.inner(area);
   f.render_widget(block, area);

   app.last_page_size = usize::from(inner.height);

   let cols = Layout::default()
      .direction(Direction::Horizontal)
      .constraints([
         Constraint::Percentage(33),
         Constraint::Length(1),
         Constraint::Percentage(33),
         Constraint::Length(1),
         Constraint::Percentage(34),
      ])
      .split(inner);

   let highlight = app.highlight_active().then_some(app.sort_order);

   let ctx = RenderCtx {
      env:        &app.env,
      labels:     &app.labels,
      units:      app.units,
      view:       app.view,
      sort_order: app.sort_order,
      total_size: app.total_size,
   };
   render_pane(
      f,
      cols[0],
      ctx,
      &mut app.prev.state,
      &app.prev.items,
      None,
      false,
   );
   render_vbar(f, cols[1]);
   render_pane(
      f,
      cols[2],
      ctx,
      &mut app.curr.state,
      &app.curr.items,
      highlight,
      true,
   );
   render_vbar(f, cols[3]);
   render_pane(
      f,
      cols[4],
      ctx,
      &mut app.next.state,
      &app.next.items,
      None,
      false,
   );
}

fn render_vbar(f: &mut Frame, area: Rect) {
   let lines = std::iter::repeat_with(|| Line::from(Span::raw("│")))
      .take(usize::from(area.height))
      .collect::<Vec<Line>>();
   f.render_widget(Paragraph::new(lines), area);
}

/// Shared context for rendering list rows.
#[derive(Clone, Copy)]
struct RenderCtx<'a> {
   env:        &'a StoreEnv<PathStats>,
   labels:     &'a HashMap<NodeId, String>,
   units:      SizeUnits,
   view:       View,
   sort_order: SortOrder,
   total_size: u64,
}

fn render_pane(
   f: &mut Frame,
   area: Rect,
   ctx: RenderCtx<'_>,
   state: &mut ListState,
   items: &[NodeId],
   highlight_sort: Option<SortOrder>,
   focused: bool,
) {
   let highlight = if focused {
      Style::default().add_modifier(Modifier::REVERSED)
   } else {
      Style::default()
   };
   render_window(f, area, state, items.len(), highlight, |i| {
      build_row(ctx, items[i], highlight_sort, area.width)
   });
}

/// Render only the visible slice of a [`List`] inside `area`.
fn render_window<'a>(
   f: &mut Frame,
   area: Rect,
   state: &mut ListState,
   len: usize,
   highlight: Style,
   row: impl Fn(usize) -> ListItem<'a>,
) {
   let height = usize::from(area.height);
   let selected = state.selected().filter(|&i| i < len);
   let mut offset = state.offset().min(len.saturating_sub(1));
   if let Some(i) = selected {
      if i < offset {
         offset = i;
      } else if height > 0 && i >= offset + height {
         offset = i + 1 - height;
      }
   }
   *state.offset_mut() = offset;

   let rows = (offset..len.min(offset + height))
      .map(row)
      .collect::<Vec<ListItem>>();
   let mut window = ListState::default().with_selected(selected.map(|i| i - offset));
   f.render_stateful_widget(
      List::new(rows).highlight_style(highlight),
      area,
      &mut window,
   );
}

fn build_row(
   ctx: RenderCtx<'_>,
   id: NodeId,
   highlight_sort: Option<SortOrder>,
   width: u16,
) -> ListItem<'static> {
   let sp = ctx.env.get(id);
   let stats = &sp.payload;
   let is_leaf = match ctx.view {
      View::References => sp.refs.is_empty(),
      View::Retained => stats.dominated.is_empty(),
   };
   let row_color = if is_leaf {
      Style::default().fg(Color::Blue)
   } else {
      Style::default()
   };

   let sig_prefix = if sp.signatures.is_empty() {
      "  "
   } else {
      "✓ "
   };
   let full_label = ctx.labels.get(&id).map_or_else(
      || {
         sp.name
            .short_with_disambiguation(stats.disambiguation_chars)
      },
      |tag| format!("{tag} {}", sp.name.short()),
   );

   let total = pretty_size(stats.total_size, ctx.units);
   let retained = pretty_size(stats.retained_size, ctx.units);

   let underline = Style::default().add_modifier(Modifier::UNDERLINED);
   let under_if = |so: SortOrder| {
      if highlight_sort == Some(so) {
         underline
      } else {
         Style::default()
      }
   };

   let mut size_spans = Vec::<Span<'static>>::new();
   if ctx.view == View::Retained {
      size_spans.push(Span::styled(
         retained,
         under_if(SortOrder::RetainedSize).patch(row_color),
      ));
      size_spans.push(Span::styled(
         format!(" ({})", pretty_percent(stats.retained_size, ctx.total_size)),
         row_color,
      ));
   } else if is_leaf {
      let style = under_if(SortOrder::ClosureSize)
         .patch(under_if(SortOrder::RetainedSize))
         .patch(row_color);
      size_spans.push(Span::styled(total, style));
   } else {
      size_spans.push(Span::styled(
         total,
         under_if(SortOrder::ClosureSize).patch(row_color),
      ));
      size_spans.push(Span::styled(" (", row_color));
      size_spans.push(Span::styled(
         retained,
         under_if(SortOrder::RetainedSize).patch(row_color),
      ));
      size_spans.push(Span::styled(")", row_color));
   }

   let full_label_len = full_label.chars().count();
   let prefix_width = sig_prefix.chars().count();
   let room_beside = |spans: &[Span<'_>]| {
      let size_width = spans
         .iter()
         .map(|s| s.content.chars().count())
         .sum::<usize>();
      (
         size_width,
         usize::from(width).saturating_sub(prefix_width + size_width + 2),
      )
   };

   let (_, wide_room) = room_beside(&size_spans);
   if wide_room < full_label_len.min(MIN_LABEL) {
      if ctx.view == View::References && !is_leaf && ctx.sort_order == SortOrder::RetainedSize {
         size_spans.splice(..2, [Span::styled("(", row_color)]);
      } else {
         size_spans.truncate(1);
      }
   }

   let (size_visible_width, room) = room_beside(&size_spans);
   let label = if full_label_len > room {
      match room {
         0 => String::new(),
         1 => "…".to_string(),
         _ => {
            let mut cut = full_label.chars().take(room - 1).collect::<String>();
            cut.push('…');
            cut
         },
      }
   } else {
      full_label
   };
   let label_width = label.chars().count();

   let pad_target =
      usize::from(width).saturating_sub(prefix_width + label_width + size_visible_width + 1);
   let padding = " ".repeat(pad_target.max(1));

   let mut spans = Vec::<Span<'static>>::new();
   spans.push(Span::styled(sig_prefix.to_string(), row_color));
   spans.push(Span::styled(
      label,
      under_if(SortOrder::Alphabetical).patch(row_color),
   ));
   spans.push(Span::raw(padding));
   spans.extend(size_spans);

   ListItem::new(Line::from(spans))
}

fn draw_info(f: &mut Frame, area: Rect, app: &App) {
   let Some(selected_id) = app.selected_id() else {
      return;
   };
   let selected = app.env.get(selected_id);
   let stats = &selected.payload;
   let highlight = app.highlight_active();

   let underline = Style::default().add_modifier(Modifier::UNDERLINED);
   let under_if = |so: SortOrder| {
      if highlight && app.sort_order == so {
         underline
      } else {
         Style::default()
      }
   };

   let (hash_part, short_part) = selected.name.split_short();
   let mut name_line = Line::from(vec![
      Span::raw(hash_part.to_string()),
      Span::styled(short_part.to_string(), under_if(SortOrder::Alphabetical)),
   ]);
   if let Some(tag) = app.labels.get(&selected_id) {
      name_line.push_span(Span::raw(format!(" ({tag})")));
   }

   let nar_size = pretty_size(selected.size, app.units);
   let closure = pretty_size(stats.total_size, app.units);
   let retained = pretty_size(stats.retained_size, app.units);

   let sizes_line = Line::from(vec![
      Span::raw(format!("NAR Size: {nar_size}")),
      Span::raw(" | "),
      Span::styled(
         format!("Closure Size: {closure}"),
         under_if(SortOrder::ClosureSize),
      ),
      Span::raw(" | "),
      Span::styled(
         format!("Retained Size: {retained}"),
         under_if(SortOrder::RetainedSize),
      ),
   ]);

   let sigs_text = if selected.signatures.is_empty() {
      "Signatures: ✗".to_string()
   } else {
      let names = selected
         .signatures
         .iter()
         .map(|s| s.key_name.clone())
         .collect::<Vec<String>>();
      format!("Signatures: {}", names.join(", "))
   };

   let parents_text = match (app.view, stats.dominator) {
      (View::References, _) => fmt_immediate_parents(&app.env, selected_id),
      (View::Retained, Some(dom)) => format!("Retained by: {}", app.env.get(dom).name.short()),
      (View::Retained, None) if app.env.roots.contains(&selected_id) => {
         "Retained by: nothing, this is a root".to_string()
      },
      (View::Retained, None) => {
         "Retained by: several roots, so deleting any one root keeps it".to_string()
      },
   };

   let mut lines = vec![
      name_line,
      sizes_line,
      Line::from(sigs_text),
      Line::from(parents_text),
   ];
   if let Some(message) = app.yank_message() {
      lines.push(Line::from(Span::styled(
         message.to_string(),
         Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD),
      )));
   }
   let p = Paragraph::new(lines).wrap(Wrap { trim: false });
   f.render_widget(p, area);
}

#[expect(
   clippy::rest_pattern_accessible_field,
   reason = "conflicts with unneeded_field_pattern"
)]
fn draw_modal(f: &mut Frame, screen: Rect, ctx: RenderCtx<'_>, modal: &mut Modal) {
   let area = centered_rect(90, 60, screen);
   f.render_widget(Clear, area);

   match modal {
      Modal::Notice { title, body } => {
         let block = Block::default().borders(Borders::ALL).title(title.as_str());
         let p = Paragraph::new(body.as_str())
            .block(block)
            .wrap(Wrap { trim: false });
         f.render_widget(p, area);
      },
      Modal::WhyDepends {
         paths,
         state,
         h_scroll,
      } => {
         let block = Block::default().borders(Borders::ALL).title("why-depends");
         let inner = block.inner(area);
         f.render_widget(block, area);
         let highlight = Style::default().add_modifier(Modifier::REVERSED);
         render_window(f, inner, state, paths.len(), highlight, |i| {
            ListItem::new(render_path_line(ctx.env, &paths[i], *h_scroll))
         });
      },
      Modal::Roots {
         title,
         lines,
         state,
         ..
      } => {
         let block = Block::default().borders(Borders::ALL).title(title.as_str());
         let inner = block.inner(area);
         f.render_widget(block, area);
         let highlight = Style::default().add_modifier(Modifier::REVERSED);
         render_window(f, inner, state, lines.len(), highlight, |i| {
            ListItem::new(lines[i].as_str())
         });
      },
      Modal::Search {
         left,
         right,
         results,
         state,
      } => {
         let block = Block::default().borders(Borders::ALL).title("Search");
         let inner = block.inner(area);
         f.render_widget(block, area);
         let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(2), Constraint::Min(1)])
            .split(inner);
         let input_line = Line::from(vec![
            Span::raw(left.as_str()),
            Span::styled("|", Style::default().add_modifier(Modifier::REVERSED)),
            Span::raw(right.as_str()),
         ]);
         f.render_widget(Paragraph::new(input_line), chunks[0]);
         let row_width = chunks[1].width;
         let highlight = Style::default().add_modifier(Modifier::REVERSED);
         render_window(f, chunks[1], state, results.len(), highlight, |i| {
            build_row(ctx, results[i], None, row_width)
         });
      },
   }
}

fn render_path_line(env: &StoreEnv<PathStats>, path: &[NodeId], h_scroll: u16) -> Line<'static> {
   let mut full = String::new();
   for (i, &id) in path.iter().enumerate() {
      full.push_str(env.get(id).name.short());
      if i + 1 < path.len() {
         full.push_str(" → ");
      }
   }
   let skip = usize::from(h_scroll);
   let visible = full.chars().skip(skip).collect::<String>();
   Line::from(visible)
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
   let popup_layout = Layout::default()
      .direction(Direction::Vertical)
      .constraints([
         Constraint::Percentage((100 - percent_y) / 2),
         Constraint::Percentage(percent_y),
         Constraint::Percentage((100 - percent_y) / 2),
      ])
      .split(r);

   Layout::default()
      .direction(Direction::Horizontal)
      .constraints([
         Constraint::Percentage((100 - percent_x) / 2),
         Constraint::Percentage(percent_x),
         Constraint::Percentage((100 - percent_x) / 2),
      ])
      .split(popup_layout[1])[1]
}
