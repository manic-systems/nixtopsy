use std::collections::{
   BTreeMap,
   BTreeSet,
   HashSet,
   VecDeque,
};

use crate::store::{
   NodeId,
   StoreEnv,
   StoreName,
};

#[derive(Debug, Clone)]
pub struct PathStats {
   pub total_size:           u64,
   pub retained_size:        u64,
   pub immediate_parents:    Vec<NodeId>,
   /// [`None`] when kept alive directly by one or more roots.
   pub dominator:            Option<NodeId>,
   pub dominated:            Vec<NodeId>,
   pub disambiguation_chars: usize,
}

/// Postorder traversal of paths reachable from `env.roots`.
fn postorder<P>(env: &StoreEnv<P>) -> Vec<NodeId> {
   let mut visited = vec![false; env.paths.len()];
   let mut order = Vec::with_capacity(env.paths.len());
   let mut stack = Vec::<(NodeId, usize)>::new();
   for &root in &env.roots {
      if visited[root] {
         continue;
      }
      visited[root] = true;
      stack.push((root, 0));
      while let Some((id, next)) = stack.last_mut() {
         if let Some(&child) = env.get(*id).refs.get(*next) {
            *next += 1;
            if !visited[child] {
               visited[child] = true;
               stack.push((child, 0));
            }
         } else {
            order.push(*id);
            stack.pop();
         }
      }
   }
   order
}

/// Compute closure sizes using per-path bitsets.
fn closure_sizes(env: &StoreEnv<()>, order: &[NodeId]) -> Vec<u64> {
   let words = order.len().div_ceil(64);
   let size_by_rank = order
      .iter()
      .map(|&id| env.get(id).size)
      .collect::<Vec<u64>>();
   let mut pending = vec![0_usize; env.paths.len()];
   for &id in order {
      for &r in &env.get(id).refs {
         pending[r] += 1;
      }
   }

   let mut sets = vec![Vec::<u64>::new(); env.paths.len()];
   let mut closure = vec![0; env.paths.len()];
   for (own, &id) in order.iter().enumerate() {
      let mut set = vec![0_u64; words];
      set[own / 64] |= 1 << (own % 64);
      for &r in &env.get(id).refs {
         for (word, child) in set.iter_mut().zip(&sets[r]) {
            *word |= child;
         }
         // Drop once the last parent has merged it.
         pending[r] -= 1;
         if pending[r] == 0 {
            sets[r] = Vec::new();
         }
      }

      let mut total = 0;
      for (&word, chunk) in set.iter().zip(size_by_rank.chunks(64)) {
         if word == 0 {
            continue;
         }
         for (bit, &size) in chunk.iter().enumerate() {
            if (word >> bit) & 1 != 0 {
               total += size;
            }
         }
      }
      closure[id] = total;
      if pending[id] > 0 {
         sets[id] = set;
      }
   }
   closure
}

/// Cooper, Harvey and Kennedy, "A Simple, Fast Dominance Algorithm" (2001).
fn dominators(
   order: &[NodeId],
   rank: &[usize],
   parents: &[BTreeSet<NodeId>],
   is_root: &[bool],
) -> Vec<Option<NodeId>> {
   let virtual_root = order.len();
   let mut idom = vec![virtual_root; order.len() + 1];

   let intersect = |doms: &[usize], mut a: usize, mut b: usize| {
      while a != b {
         while a < b {
            a = doms[a];
         }
         while b < a {
            b = doms[b];
         }
      }
      a
   };

   // Store graphs are DAGs, so one reverse-postorder pass finds every immediate
   // dominator.
   for (own, &id) in order.iter().enumerate().rev() {
      let mut preds = parents[id]
         .iter()
         .map(|&p| rank[p])
         .chain(is_root[id].then_some(virtual_root));
      if let Some(first) = preds.next() {
         idom[own] = preds.fold(first, |cur, pred| intersect(&idom, pred, cur));
      }
   }

   let mut out = vec![None; rank.len()];
   for (&id, &dom) in order.iter().zip(&idom) {
      out[id] = (dom != virtual_root).then(|| order[dom]);
   }
   out
}

fn immediate_parents_map(env: &StoreEnv<()>) -> Vec<BTreeSet<NodeId>> {
   let mut m = std::iter::repeat_with(BTreeSet::<NodeId>::new)
      .take(env.paths.len())
      .collect::<Vec<_>>();
   for (parent_id, sp) in env.enumerate() {
      for &r in &sp.refs {
         m[r].insert(parent_id);
      }
   }
   m
}

fn disambiguation_chars(env: &StoreEnv<()>) -> Vec<usize> {
   // Bucket NodeIds by their short text. For each bucket, find the smallest n
   // (step of 2) such that `short_with_disambiguation(n)` makes all names in
   // the bucket distinct.
   let mut by_short = BTreeMap::<String, Vec<NodeId>>::new();
   for (id, sp) in env.enumerate() {
      let (_, short) = sp.name.split_short();
      by_short.entry(short.to_string()).or_default().push(id);
   }

   let mut out = vec![0_usize; env.paths.len()];
   for ids in by_short.values() {
      let names = ids.iter().map(|&id| &env.get(id).name).collect::<Vec<_>>();
      let n = disambiguate(&names);
      for &id in ids {
         out[id] = n;
      }
   }
   out
}

fn disambiguate(names: &[&StoreName]) -> usize {
   let mut n = 0;
   loop {
      if all_unique(names, n) {
         return n;
      }
      n += 2;
      if n > 64 {
         // sane cap; shouldn't realistically happen
         return n;
      }
   }
}

fn all_unique(names: &[&StoreName], n: usize) -> bool {
   let mut seen = HashSet::<String>::with_capacity(names.len());
   for name in names {
      let key = name.short_with_disambiguation(n);
      if !seen.insert(key) {
         return false;
      }
   }
   true
}

#[must_use = "returns the store environment with computed stats"]
pub fn calculate_path_stats(env: StoreEnv<()>) -> StoreEnv<PathStats> {
   let order = postorder(&env);
   let mut rank = vec![usize::MAX; env.paths.len()];
   for (own, &id) in order.iter().enumerate() {
      rank[id] = own;
   }
   let mut is_root = vec![false; env.paths.len()];
   for &root in &env.roots {
      is_root[root] = true;
   }

   let parents = immediate_parents_map(&env);
   let closure = closure_sizes(&env, &order);
   let idom = dominators(&order, &rank, &parents, &is_root);
   let disamb = disambiguation_chars(&env);

   let mut retained = env.paths.iter().map(|sp| sp.size).collect::<Vec<u64>>();
   let mut dominated = vec![Vec::<NodeId>::new(); env.paths.len()];
   for &id in &order {
      if let Some(dom) = idom[id] {
         retained[dom] += retained[id];
         dominated[dom].push(id);
      }
   }

   let stats = closure
      .into_iter()
      .zip(retained)
      .zip(parents)
      .zip(idom)
      .zip(dominated)
      .zip(disamb)
      .map(
         |(((((total_size, retained_size), parent_set), dominator), children), chars)| {
            PathStats {
               total_size,
               retained_size,
               immediate_parents: parent_set.into_iter().collect(),
               dominator,
               dominated: children,
               disambiguation_chars: chars,
            }
         },
      );
   StoreEnv {
      store: env.store,
      paths: env
         .paths
         .into_iter()
         .zip(stats)
         .map(|(sp, payload)| sp.with_payload(payload))
         .collect(),
      roots: env.roots,
   }
}

/// Path from the top of the dominator tree down to `target`.
#[must_use = "returns the dominator path to target"]
pub fn dominator_chain(env: &StoreEnv<PathStats>, target: NodeId) -> Vec<NodeId> {
   let mut chain = vec![target];
   let mut cur = target;
   while let Some(dom) = env.get(cur).payload.dominator {
      chain.push(dom);
      cur = dom;
   }
   chain.reverse();
   chain
}

/// Returns the shortest path from some root to `target`, in root-first order.
#[must_use = "returns the shortest dependency path to target"]
pub fn shortest_path_to(env: &StoreEnv<PathStats>, target: NodeId) -> Vec<NodeId> {
   let mut best = Option::<Vec<NodeId>>::None;
   for &root in &env.roots {
      if let Some(path) = bfs_path(env, root, target) {
         match &best {
            Some(b) if b.len() <= path.len() => {},
            _ => best = Some(path),
         }
      }
   }
   best.unwrap_or_default()
}

fn bfs_path<P>(env: &StoreEnv<P>, root: NodeId, target: NodeId) -> Option<Vec<NodeId>> {
   let n = env.paths.len();
   let mut prev = vec![Option::<NodeId>::None; n];
   let mut visited = vec![false; n];
   let mut queue = VecDeque::<NodeId>::new();
   queue.push_back(root);
   visited[root] = true;
   while let Some(id) = queue.pop_front() {
      if id == target {
         let mut path = vec![id];
         let mut cur = id;
         while let Some(parent) = prev[cur] {
            cur = parent;
            path.push(cur);
         }
         path.reverse();
         return Some(path);
      }
      for &r in &env.get(id).refs {
         if !visited[r] {
            visited[r] = true;
            prev[r] = Some(id);
            queue.push_back(r);
         }
      }
   }
   None
}

/// All paths from each root down to `target`. Returns a flat list of paths,
/// with an overall cap of 1,000,000 nodes per root subtree and at most 10,000
/// root subtrees combined.
#[must_use = "returns dependency paths to target"]
pub fn why_depends(env: &StoreEnv<PathStats>, target: NodeId) -> Vec<Vec<NodeId>> {
   // First, compute the set of nodes that can transitively reach `target`.
   // We walk backwards via `immediate_parents`. Without this prefilter, the
   // DFS budget can be exhausted by huge irrelevant branches that never reach
   // `target`, hiding real results.
   let n = env.paths.len();
   let mut reaches_target = vec![false; n];
   {
      let mut queue = std::collections::VecDeque::<NodeId>::new();
      queue.push_back(target);
      reaches_target[target] = true;
      while let Some(id) = queue.pop_front() {
         for &p in &env.get(id).payload.immediate_parents {
            if !reaches_target[p] {
               reaches_target[p] = true;
               queue.push_back(p);
            }
         }
      }
   }

   let mut out = Vec::<Vec<NodeId>>::new();
   let cap = 1_000_000;
   let mut subtree_count = 0_usize;

   for &root in &env.roots {
      if subtree_count >= 10_000 {
         break;
      }
      if !reaches_target[root] {
         continue;
      }
      let before = out.len();
      collect_paths(env, root, target, cap, &reaches_target, &mut out);
      if out.len() > before {
         subtree_count += 1;
      }
   }
   out
}

/// Iterative DFS from `start`, recording every root→`target` path into `out`.
/// Truncates after `cap` total nodes pushed onto the path.
fn collect_paths<P>(
   env: &StoreEnv<P>,
   start: NodeId,
   target: NodeId,
   cap: usize,
   reaches_target: &[bool],
   out: &mut Vec<Vec<NodeId>>,
) {
   let mut path = vec![start];
   // (node, next-child-index-to-try)
   let mut frames = vec![(start, 0)];
   let mut nodes_used = 1;

   while let Some(frame) = frames.last_mut() {
      let (cur, idx) = *frame;
      if cur == target {
         out.push(path.clone());
         path.pop();
         frames.pop();
         continue;
      }
      let refs = &env.get(cur).refs;

      // Find the next child that can reach `target`. Pruning here is what
      // keeps the cap accurate: dead branches don't consume budget.
      let next = (idx..refs.len()).find(|&i| reaches_target[refs[i]]);
      let Some(next_idx) = next else {
         path.pop();
         frames.pop();
         continue;
      };

      let child = refs[next_idx];
      // Bump the parent frame so we resume after this child on backtrack.
      frame.1 = next_idx + 1;

      if nodes_used >= cap {
         break;
      }
      nodes_used += 1;
      path.push(child);
      frames.push((child, 0));
   }
}

/// Build a one-line summary of immediate parents for the given node.
#[must_use = "returns the formatted parent summary"]
pub fn fmt_immediate_parents(env: &StoreEnv<PathStats>, id: NodeId) -> String {
   let parents = &env.get(id).payload.immediate_parents;
   if parents.is_empty() {
      return "Immediate Parents: -".to_string();
   }
   let mut names = parents
      .iter()
      .map(|&pid| env.get(pid).name.short())
      .collect::<Vec<&str>>();
   names.sort_by_key(|a| a.to_lowercase());
   format!(
      "Immediate Parents ({}): {}",
      parents.len(),
      names.join(", ")
   )
}
