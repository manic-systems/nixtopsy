use std::io::{
   self,
   Write,
};

use serde::Serialize;

use crate::{
   stats::PathStats,
   store::StoreEnv,
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Output<'a> {
   roots: Vec<String>,
   paths: Vec<PathEntry<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PathEntry<'a> {
   path:          String,
   nar_size:      u64,
   closure_size:  u64,
   retained_size: u64,
   references:    Vec<String>,
   /// Immediate dominator, or `null` at the top level.
   dominator:     Option<String>,
   signatures:    Vec<&'a str>,
}

/// Write all paths with their sizes, references, and dominators as JSON.
pub fn write<W>(env: &StoreEnv<PathStats>, mut out: W) -> io::Result<()>
where
   W: Write,
{
   let full = |id| env.get(id).name.to_path(&env.store);
   let output = Output {
      roots: env.roots.iter().map(|&id| full(id)).collect(),
      paths: env
         .all()
         .map(|sp| {
            PathEntry {
               path:          sp.name.to_path(&env.store),
               nar_size:      sp.size,
               closure_size:  sp.payload.total_size,
               retained_size: sp.payload.retained_size,
               references:    sp.refs.iter().map(|&id| full(id)).collect(),
               dominator:     sp.payload.dominator.map(full),
               signatures:    sp.signatures.iter().map(|s| s.key_name.as_str()).collect(),
            }
         })
         .collect(),
   };
   serde_json::to_writer(&mut out, &output)?;
   out.write_all(b"\n")
}
