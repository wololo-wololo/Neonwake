use super::*;

fn bounded(mut l: Limits) -> Limits {
    let d = Limits::default();
    macro_rules! cap { ($($f:ident),*) => { $(l.$f = l.$f.min(d.$f);)* }; }
    cap!(
        modules,
        headers,
        inputs,
        logical,
        mappings,
        rounded_backings,
        mapped_views
    );
    macro_rules! inspection { ($($f:ident),*) => { $(l.inspection.$f = l.inspection.$f.min(d.inspection.$f);)* }; }
    inspection!(
        records,
        symbols,
        relocations,
        strings,
        arrays,
        reads,
        workspace
    );
    l
}
pub(super) fn plan<'a>(
    inputs: &[ModuleInput<'a>],
    backend: Backend,
    limits: Limits,
) -> Result<SparseProcessPlan<'a>, Error> {
    let limits = bounded(limits);
    if inputs.is_empty() || inputs.len() > limits.modules {
        return Err(Error::Limit);
    }
    if inputs
        .iter()
        .filter(|i| i.placement.role == Role::Main)
        .count()
        != 1
    {
        return Err(Error::Placement);
    }
    let mut input_bytes = 0;
    for i in inputs {
        add(&mut input_bytes, i.bytes.len(), limits.inputs)?;
    }
    let mut ordinals: Vec<_> = inputs.iter().map(|i| i.placement.ordinal).collect();
    ordinals.sort_unstable();
    if ordinals.windows(2).any(|p| p[0] == p[1]) {
        return Err(Error::Placement);
    }
    let mut budget = Budget::new(limits.inspection);
    // Bounded envelope/source bookkeeping: 512 entries, 128 headers, normalized
    // spans/coverage and parser sorting workspace, plus layout and plan capacity.
    // Conservative per-module reservation precedes even Container::parse. Unused
    // capacity remains charged while the supplied set lives; no RSS claim.
    let mut workspace = Vec::with_capacity(inputs.len() + 1);
    workspace.push(budget.reserve(inputs.len() * 2048)?);
    let mut layouts = Vec::with_capacity(inputs.len());
    let mut headers = 0;
    let mut cost = StorageCost::default();
    for i in inputs {
        workspace.push(budget.reserve(256 << 10)?);
        let container = Container::parse(i.bytes)?;
        add(&mut headers, container.program_count(), limits.headers)?;
        let layout = SparseModulePlan::new(container.program_payloads()?, i.placement)?;
        debug_assert_eq!(layout.source.input_bytes, i.bytes.len());
        for s in &layout.segments {
            let size = usize::try_from(s.range.len()).map_err(|_| Error::Limit)?;
            let initialized =
                usize::try_from(s.file.end - s.file.start).map_err(|_| Error::Limit)?;
            let (rounded, mapped) = nw_memory::initial_storage_cost(backend, size)?;
            add(&mut cost.logical_bytes, size, limits.logical)?;
            add(&mut cost.mappings, 1, limits.mappings)?;
            add(
                &mut cost.rounded_backing_bytes,
                rounded,
                limits.rounded_backings,
            )?;
            add(&mut cost.mapped_view_bytes, mapped, limits.mapped_views)?;
            add(&mut cost.initialized_bytes, initialized, limits.logical)?;
            add(&mut cost.zero_bytes, size - initialized, limits.logical)?;
            cost.copy_chunks = cost
                .copy_chunks
                .checked_add(initialized.div_ceil(COPY_CHUNK))
                .ok_or(Error::Overflow)?;
        }
        layouts.push(layout);
    }
    // Each module's union excludes its holes. Inside a module byte overlaps were
    // already rejected; across modules even shared layout pages are forbidden.
    let mut pages = Vec::with_capacity(cost.mappings);
    for l in &layouts {
        pages.extend(l.pages.iter().cloned());
    }
    pages.sort_unstable_by_key(|r| r.start);
    if pages.windows(2).any(|p| p[0].end > p[1].start) {
        return Err(Error::Placement);
    }
    let mut modules = Vec::with_capacity(layouts.len());
    for layout in layouts {
        let metadata = dynamic::inspect_budgeted(&layout.source, &mut budget)?;
        modules.push(PlannedModule { layout, metadata });
    }
    Ok(SparseProcessPlan {
        modules,
        cost,
        backend,
        memory_capacity: cost.logical_bytes,
        object_bytes: 0,
        logical_limit: limits.logical,
        runtime_headroom: 0,
        inspection: budget.usage,
        _workspace: workspace,
    })
}
