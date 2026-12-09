use arcstr::ArcStr;
use itertools::Itertools;
use oxc_index::{IndexVec, index_vec};
use rolldown_common::{
  Chunk, ChunkIdx, ChunkKind, ChunkMeta, ChunkModulesOrderBy, ChunkTable, EcmaViewMeta, ModuleIdx,
  PostChunkOptimizationOperation, RuntimeHelper, SymbolRef,
};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{SharedOptions, stages::link_stage::LinkStageOutput};

/// A static import of a chunk, from another chunk or from an external module, in the order in which
/// the rendered chunk imports them.
#[derive(Debug, Hash, PartialEq, Eq, Clone, Copy)]
pub enum StaticImport {
  Chunk(ChunkIdx),
  External(ModuleIdx),
}

#[derive(Debug)]
pub struct ChunkGraph {
  pub chunk_table: ChunkTable,
  pub sorted_chunk_idx_vec: Vec<ChunkIdx>,
  /// Module to chunk that contains the module
  pub module_to_chunk: IndexVec<ModuleIdx, Option<ChunkIdx>>,
  pub entry_module_to_entry_chunk: FxHashMap<ModuleIdx, ChunkIdx>,
  /// Maps each CJS namespace symbol in a chunk to the first (`import_cjs`) namespace symbol in
  /// that chunk's merge group. When `import_cjs` is re-exported from the chunk, `SymbolRefDb`
  /// links the group to the re-export alias instead so exported and internal references share one
  /// binding name; this map still points at `import_cjs` so only the remaining `toESM`
  /// declarations are omitted by the finalizer.
  pub finalized_cjs_ns_map_idx_vec: IndexVec<ChunkIdx, FxHashMap<SymbolRef, SymbolRef>>,
  pub static_imports: IndexVec<ChunkIdx, Vec<StaticImport>>,
  /// This map stores the reference IDs from `this.emitFile({ type: 'chunk' })`.
  /// Each key is the index of an entry chunk.
  /// If the chunk optimizer removes a facade, the map keeps the index and IDs of that facade.
  ///
  /// Use [`ChunkGraph::emitted_chunk_reference_ids_by_file`] to group the IDs by output chunk.
  pub chunk_idx_to_reference_ids: FxHashMap<ChunkIdx, Vec<ArcStr>>,
  /// Chunks that expose a module namespace for a rewritten dynamic import. The exporting chunk
  /// can be the implementation chunk or a retained dynamic facade that re-exports the namespace.
  pub common_chunk_exported_facade_chunk_namespace: FxHashMap<ChunkIdx, FxHashSet<ModuleIdx>>,
  /// Modules from emitted chunks with AllowExtension that were merged into common chunks.
  /// Their export names should be preserved (not minified).
  pub common_chunk_preserve_export_names_modules: FxHashMap<ChunkIdx, FxHashSet<ModuleIdx>>,
  /// Tracks chunks that have been removed during post-optimization of code splitting.
  ///
  /// Since chunks are stored in an `IndexVec`, we have two options when removing chunks:
  /// 1. Remove them and re-index the entire chunk table
  /// 2. Keep them in place and mark them as dead
  ///
  /// We use the second approach to avoid the overhead of re-indexing at the cost of some extra memory.
  pub post_chunk_optimization_operations: FxHashMap<ChunkIdx, PostChunkOptimizationOperation>,
  /// Facade entry chunk elimination did not run (common-chunk merging is off, which a
  /// top-level-await build forces), so every dynamic entry hosted elsewhere kept its facade.
  pub dynamic_entry_facades_retained: bool,
  pub native_commonjs_definitions:
    FxHashMap<ChunkIdx, crate::utils::native_records::CommonJsDefinition>,
}

impl ChunkGraph {
  pub fn new(modules_len: usize) -> Self {
    Self {
      chunk_table: ChunkTable::default(),
      module_to_chunk: index_vec![None; modules_len],
      sorted_chunk_idx_vec: Vec::new(),
      entry_module_to_entry_chunk: FxHashMap::default(),
      finalized_cjs_ns_map_idx_vec: index_vec![],
      static_imports: index_vec![],
      chunk_idx_to_reference_ids: FxHashMap::default(),
      common_chunk_exported_facade_chunk_namespace: FxHashMap::default(),
      common_chunk_preserve_export_names_modules: FxHashMap::default(),
      post_chunk_optimization_operations: FxHashMap::default(),
      dynamic_entry_facades_retained: false,
      native_commonjs_definitions: FxHashMap::default(),
    }
  }

  pub fn sorted_chunks(&self) -> impl ExactSizeIterator<Item = &Chunk> {
    self.sorted_chunk_idx_vec.iter().map(move |&id| &self.chunk_table.chunks[id])
  }

  /// This method groups the reference IDs of emitted entries by the index of the output chunk.
  ///
  /// If the chunk optimizer removes an entry facade from the output, another chunk provides the
  /// exports in the entry signature. That chunk contains the entry module.
  /// The method finds the index of that chunk in `entry_module_to_entry_chunk`.
  ///
  /// See the `ChunkGraph` section in `internal-docs/code-splitting/implementation.md`.
  pub fn emitted_chunk_reference_ids_by_file(&self) -> FxHashMap<ChunkIdx, Vec<ArcStr>> {
    let mut reference_ids_by_file: FxHashMap<ChunkIdx, Vec<ArcStr>> = FxHashMap::default();
    for (&chunk_idx, reference_ids) in &self.chunk_idx_to_reference_ids {
      let file_chunk_idx = match self.chunk_table[chunk_idx].kind {
        ChunkKind::EntryPoint { module, .. }
          if self.post_chunk_optimization_operations.contains_key(&chunk_idx) =>
        {
          self.entry_module_to_entry_chunk.get(&module).copied().unwrap_or(chunk_idx)
        }
        ChunkKind::EntryPoint { .. } | ChunkKind::Common => chunk_idx,
      };
      reference_ids_by_file
        .entry(file_chunk_idx)
        .or_default()
        .extend(reference_ids.iter().cloned());
    }
    reference_ids_by_file
  }
  pub fn add_chunk(&mut self, chunk: Chunk) -> ChunkIdx {
    let idx = self.chunk_table.push(chunk);
    self.finalized_cjs_ns_map_idx_vec.push(FxHashMap::default());
    self.static_imports.push(Vec::new());
    idx
  }

  /// Not removed by post-chunk-optimization (order-wrap lowering can remove chunks).
  pub fn chunk_is_live(&self, chunk_idx: ChunkIdx) -> bool {
    self.post_chunk_optimization_operations.get(&chunk_idx)
      != Some(&PostChunkOptimizationOperation::Removed)
  }

  /// The module is assigned to a live chunk that still contains it.
  ///
  /// O(1) on purpose: this is called for every canonical referenced symbol of every included
  /// statement under strict execution order (`add_depended_symbol_with_wrapped_esm_init`), so the
  /// former `chunk.modules.contains(&module_idx)` linear scan made the pass quadratic on large
  /// chunks. Dropping the scan is sound because of this invariant:
  ///
  ///   whenever `module_to_chunk[m] == Some(c)` and `c` is live, `c.modules` contains `m`.
  ///
  /// `add_module_to_chunk` establishes it (it sets `module_to_chunk[m]` and pushes `m` onto
  /// `c.modules` together). Every site that later removes a module from a chunk's `modules` list
  /// preserves it by pairing the removal with one of:
  ///   - clearing `module_to_chunk[m]` to `None` (unused-runtime sweep, `sweep_unused_runtime_module`);
  ///   - reassigning `module_to_chunk[m]` to the destination chunk via `add_module_to_chunk`
  ///     (runtime relocation in `ensure_runtime_module_for_order_wraps`, the runtime→target merge,
  ///     and `apply_common_chunk_merges`);
  ///   - marking the emptied source chunk `Removed` (so `chunk_is_live` returns false).
  ///
  /// No site removes a module while leaving `module_to_chunk[m]` pointed at a still-live chunk, so
  /// there is no residual case that would need a separate removed-module set.
  pub fn module_is_in_live_chunk(&self, module_idx: ModuleIdx) -> bool {
    self.module_to_chunk[module_idx].is_some_and(|chunk_idx| self.chunk_is_live(chunk_idx))
  }

  /// Whether the entry facade loads the implementation and re-exports its namespace.
  /// The facade also runs entry initialization, so importers only read the namespace.
  pub fn entry_facade_forwards_namespace(&self, chunk_idx: ChunkIdx, module: ModuleIdx) -> bool {
    self.chunk_is_live(chunk_idx)
      && self.chunk_table[chunk_idx].entry_module_idx() == Some(module)
      && self.module_to_chunk[module] != Some(chunk_idx)
      && self
        .common_chunk_exported_facade_chunk_namespace
        .get(&chunk_idx)
        .is_some_and(|modules| modules.contains(&module))
  }

  /// Render order: user-defined entries, then emitted entries, each by index and only when
  /// absent from post-chunk operations; other chunks follow execution order.
  pub fn rebuild_sorted_chunk_idx_vec(&mut self, only_live: bool) {
    self.sorted_chunk_idx_vec = self
      .chunk_table
      .iter_enumerated()
      .filter(|(chunk_idx, _)| !only_live || self.chunk_is_live(*chunk_idx))
      .sorted_unstable_by_key(|(index, chunk)| match &chunk.kind {
        ChunkKind::EntryPoint { meta, .. }
          if !self.post_chunk_optimization_operations.contains_key(index)
            && meta.intersects(ChunkMeta::UserDefinedEntry | ChunkMeta::EmittedChunk) =>
        {
          (u8::from(!meta.contains(ChunkMeta::UserDefinedEntry)), index.raw())
        }
        _ => (2, chunk.exec_order),
      })
      .map(|(idx, _)| idx)
      .collect();
  }

  pub fn add_module_to_chunk(
    &mut self,
    module_idx: ModuleIdx,
    chunk_idx: ChunkIdx,
    depended_runtime_helper: RuntimeHelper,
  ) {
    self.chunk_table.chunks[chunk_idx].modules.push(module_idx);
    self.module_to_chunk[module_idx] = Some(chunk_idx);
    self.chunk_table.chunks[chunk_idx].depended_runtime_helper.insert(depended_runtime_helper);
  }

  pub fn sort_chunk_modules(&mut self, link_output: &LinkStageOutput, options: &SharedOptions) {
    // Sort modules in each chunk by execution order
    self.chunk_table.iter_mut().for_each(|chunk| {
      if matches!(
        options.experimental.chunk_modules_order.unwrap_or_default(),
        ChunkModulesOrderBy::ExecOrder
      ) {
        chunk.modules.sort_unstable_by_key(|idx| link_output.module_table[*idx].exec_order());
        return;
      }

      // group those leaf module that has no side effects together.
      let mut side_effects_free_leaf_modules = vec![];
      let mut rest = vec![];
      let mut runtime_related = vec![];
      for &module_idx in &chunk.modules {
        let module = &link_output.module_table[module_idx];
        if module_idx == link_output.runtime.id() {
          runtime_related.push(module_idx);
          continue;
        }
        if let Some(normal) = module.as_normal()
          && normal.import_records.is_empty()
          && !normal.meta.contains(EcmaViewMeta::ExecutionOrderSensitive)
        {
          side_effects_free_leaf_modules.push(module_idx);
        } else {
          rest.push(module_idx);
        }
      }
      side_effects_free_leaf_modules
        .sort_unstable_by_key(|idx| link_output.module_table[*idx].id().as_str());
      rest.sort_unstable_by_key(|idx| link_output.module_table[*idx].exec_order());
      runtime_related.sort_unstable_by_key(|idx| link_output.module_table[*idx].exec_order());

      chunk.modules = runtime_related
        .into_iter()
        .chain(side_effects_free_leaf_modules.into_iter().chain(rest))
        .collect_vec();
    });
  }
}
