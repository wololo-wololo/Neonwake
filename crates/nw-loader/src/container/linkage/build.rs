use super::{
    cost::{self, Owned, Work},
    identity::{self, Match},
    *,
};
use std::cmp::Ordering;

pub(super) fn analyze<'a>(
    plan: &'a SparseProcessPlan<'a>,
    limits: Limits,
) -> Result<LinkageReport<'a>, Error> {
    let mut w = Work::new(limits);
    analyze_budgeted(plan, &mut w)
}
fn analyze_budgeted<'a>(
    plan: &'a SparseProcessPlan<'a>,
    w: &mut Work,
) -> Result<LinkageReport<'a>, Error> {
    // Admission precedes every output allocation and every name access.
    let (mut names, mut symbols, mut relocations, mut records) = (0, 0, 0, 0);
    for m in plan.modules() {
        let d = m.metadata();
        cost::charge(&mut records, d.names().len(), w.limits.declarations)?;
        cost::charge(&mut records, d.attributes().len(), w.limits.declarations)?;
        // Names are a subset of the records already admitted above.
        names += d.names().len();
        cost::charge(&mut symbols, d.symbols().len(), w.limits.symbols)?;
        cost::charge(
            &mut relocations,
            d.relocations().len(),
            w.limits.relocations,
        )?;
    }
    w.usage.declarations = records;
    w.usage.symbols = symbols;
    w.usage.relocations = relocations;
    let mut declarations = Owned::new(names, w)?;
    let mut local = Owned::new(names, w)?;
    let mut providers = Owned::new(names, w)?;
    let mut exports = Owned::new(symbols, w)?;
    let mut requirements = Owned::new(symbols, w)?;
    let mut dependencies = Owned::new(names, w)?;
    for (module_index, m) in plan.modules().iter().enumerate() {
        let d = m.metadata();
        for (record_index, source) in d.names().iter().enumerate() {
            let name = d
                .record_name(record_index)
                .ok_or(Error::MetadataInvariant)?;
            w.bytes(name.len())?;
            let (family, kind) = identity::declaration(source.tag);
            let index = declarations.len();
            declarations.push(Declaration {
                module_index,
                record_index,
                source,
                family,
                kind,
                name,
                id: (source.raw >> 48) as u16,
                version: (source.raw >> 32) as u16,
            });
            if matches!(
                kind,
                DeclarationKind::ModuleExport
                    | DeclarationKind::ModuleImport
                    | DeclarationKind::LibraryExport
                    | DeclarationKind::LibraryImport
            ) {
                local.push((index, 0));
            }
            if (family == NamespaceFamily::Newer && kind == DeclarationKind::ModuleExport)
                || kind == DeclarationKind::Soname
            {
                providers.push(index);
            }
        }
    }
    // Rank module/library names once across the supplied set. Equal bytes share
    // a rank (only equality matters; byte order just keeps the old sort order), so
    // identity keys compare integers instead of names in every later sort and
    // search. An import name that no export declares holds a rank no candidate
    // has, so its searches stay empty and fall through to the same outcomes.
    cost::sort(&mut local, |&(a, _), &(b, _)| {
        w.compare(declarations[a].name, declarations[b].name)
    })?;
    for i in 1..local.len() {
        let order = w.compare(
            declarations[local[i - 1].0].name,
            declarations[local[i].0].name,
        )?;
        // At most `declarations` (16,384) ranks, so u32 cannot overflow.
        local[i].1 = local[i - 1].1 + u32::from(!order.is_eq());
    }
    cost::sort(&mut local, |&(a, _), &(b, _)| {
        let (a, b) = (&declarations[a], &declarations[b]);
        Ok((a.module_index, a.kind, a.id).cmp(&(b.module_index, b.kind, b.id)))
    })?;
    cost::sort(&mut providers, |&a, &b| {
        provider_compare(&declarations[a], &declarations[b], true, w)
    })?;
    for (module_index, m) in plan.modules().iter().enumerate() {
        for (symbol_index, s) in m.metadata().symbols().iter().enumerate() {
            let name = m
                .metadata()
                .symbol_name(symbol_index)
                .ok_or(Error::MetadataInvariant)?;
            // Three full passes conservatively cover NID validation, separators,
            // minimal-token checks and ID decoding; charge before any byte read.
            w.bytes(name.len().checked_mul(3).ok_or(Error::Limit)?)?;
            let definition = if s.section == 0 {
                Definition::Undefined
            } else if s.kind == 6 {
                Definition::TlsOffset
            } else if s.section == 0xfff1 {
                Definition::AbsoluteValue
            } else {
                Definition::GuestValue
            };
            let decoded = identity::decode(
                name,
                module_index,
                s.kind,
                s.section != 0,
                &declarations,
                &local,
            );
            let outcome = if symbol_index == 0 {
                Outcome::NullSymbol
            } else {
                match decoded {
                    Ok(_) if s.section != 0 => Outcome::Definition,
                    Ok(_) => Outcome::MissingProvider,
                    Err(e) => e,
                }
            };
            if s.section != 0
                && let Ok(identity) = decoded
            {
                exports.push(Candidate {
                    module_index,
                    symbol_index,
                    source: s,
                    identity,
                    eligible: matches!(s.binding, 1 | 2) && matches!(s.visibility, 0 | 3),
                });
            }
            requirements.push(SymbolRequirement {
                module_index,
                symbol_index,
                source: s,
                name,
                identity: decoded.ok(),
                definition,
                outcome,
                relocation_uses: 0,
                absence_scope: None,
                candidates: 0..0,
            });
        }
    }
    // Exact newer-family module and library export scopes by (kind, name rank,
    // version, module). Only weak absence proofs below consult this index.
    let scope_count = local
        .iter()
        .filter(|&&(i, _)| scope_kind(&declarations[i]))
        .count();
    let mut scopes = Owned::new(scope_count, w)?;
    for &(i, rank) in local.iter() {
        let d = &declarations[i];
        if scope_kind(d) {
            scopes.push((d.kind, rank, d.version, d.module_index));
        }
    }
    cost::sort(&mut scopes, |a, b| Ok(a.cmp(b)))?;
    // Local ID and rank index is no longer needed. Its reservation refunds immediately.
    drop(local);
    cost::sort(&mut exports, |a, b| {
        candidate_compare(a, b.identity, b.eligible, Match::Exact, w)
    })?;
    for s in requirements
        .iter_mut()
        .filter(|s| s.definition == Definition::Undefined && s.symbol_index != 0)
    {
        if s.source.binding == 0 || matches!(s.source.visibility, 1 | 2) {
            s.outcome = Outcome::Nonexportable;
            continue;
        }
        if s.source.visibility == 3 {
            s.outcome = Outcome::UnsupportedImportPolicy;
            continue;
        }
        if let Some(key) = s.identity {
            w.usage.symbol_lookups += 1;
            let candidates = candidate_range(&exports, key, true, Match::Exact, w)?;
            s.outcome = match candidates.len() {
                1 => Outcome::ExactCandidate,
                2.. => Outcome::AmbiguousCandidates,
                _ => missing_candidate(&exports, key, s.source.binding, w)?,
            };
            s.candidates = candidates;
            if s.outcome == Outcome::UnresolvedWeakPolicy {
                s.absence_scope = absence_scope(&scopes, key)?;
            }
        }
    }
    drop(scopes);
    for (i, d) in declarations.iter().enumerate() {
        if !matches!(
            d.kind,
            DeclarationKind::ModuleImport | DeclarationKind::Needed
        ) {
            continue;
        }
        if d.family == NamespaceFamily::Legacy {
            dependencies.push(DependencyRequirement {
                declaration_index: i,
                outcome: Outcome::UnsupportedFamily,
                candidates: 0..0,
            });
            continue;
        }
        let range = cost::equal_range(&providers, |&p| {
            provider_compare(&declarations[p], d, true, w)
        })?;
        let outcome = match range.len() {
            1 => Outcome::ExactCandidate,
            2.. => Outcome::AmbiguousCandidates,
            _ => {
                if !cost::equal_range(&providers, |&p| {
                    provider_compare(&declarations[p], d, false, w)
                })?
                .is_empty()
                {
                    Outcome::VersionMismatch
                } else {
                    Outcome::MissingProvider
                }
            }
        };
        dependencies.push(DependencyRequirement {
            declaration_index: i,
            outcome,
            candidates: range,
        });
    }
    let mut relocation_requirements = RelocationRequirements::default();
    let mut offset = 0;
    for m in plan.modules() {
        for r in m.metadata().relocations() {
            let count = match r.kind {
                0 => &mut relocation_requirements.none,
                8 => &mut relocation_requirements.relative,
                1 => &mut relocation_requirements.absolute,
                6 => &mut relocation_requirements.global_data,
                7 => &mut relocation_requirements.jump_slot,
                16 if r.symbol == 0 => &mut relocation_requirements.tls_current_module,
                16 => &mut relocation_requirements.tls_symbol_module,
                17 => &mut relocation_requirements.tls_module_offset,
                18 => &mut relocation_requirements.tls_tp_offset,
                _ => &mut relocation_requirements.unsupported,
            };
            *count += 1;
            if matches!(r.kind, 1 | 6 | 7 | 16..=18) && !(r.kind == 16 && r.symbol == 0) {
                let i = usize::try_from(r.symbol).map_err(|_| Error::MetadataInvariant)?;
                if i >= m.metadata().symbols().len() {
                    return Err(Error::MetadataInvariant);
                }
                requirements[offset + i].relocation_uses += 1;
            }
        }
        offset += m.metadata().symbols().len();
    }
    w.usage.workspace_peak = w.budget.usage.workspace_peak;
    Ok(LinkageReport {
        plan,
        declarations,
        providers,
        exports,
        symbols: requirements,
        dependencies,
        relocations: relocation_requirements,
        usage: w.usage,
    })
}
fn candidate_compare(
    a: &Candidate<'_>,
    key: Identity<'_>,
    eligible: bool,
    mode: Match,
    w: &mut Work,
) -> Result<Ordering, Error> {
    let order = a.eligible.cmp(&eligible);
    if !order.is_eq() {
        return Ok(order);
    }
    a.identity.compare(key, mode, w)
}
fn candidate_range(
    a: &[Candidate<'_>],
    key: Identity<'_>,
    eligible: bool,
    mode: Match,
    w: &mut Work,
) -> Result<Range<usize>, Error> {
    cost::equal_range(a, |a| candidate_compare(a, key, eligible, mode, w))
}
fn missing_candidate(
    a: &[Candidate<'_>],
    key: Identity<'_>,
    binding: u8,
    w: &mut Work,
) -> Result<Outcome, Error> {
    for (eligible, mode, outcome) in [
        (false, Match::Exact, Outcome::Nonexportable),
        (true, Match::WithoutVersions, Outcome::VersionMismatch),
        (true, Match::WithoutKind, Outcome::IncompatibleKind),
    ] {
        if !candidate_range(a, key, eligible, mode, w)?.is_empty() {
            return Ok(outcome);
        }
    }
    Ok(if binding == 2 {
        Outcome::UnresolvedWeakPolicy
    } else {
        Outcome::MissingProvider
    })
}
fn scope_kind(d: &Declaration<'_>) -> bool {
    d.family == NamespaceFamily::Newer
        && matches!(
            d.kind,
            DeclarationKind::ModuleExport | DeclarationKind::LibraryExport
        )
}
/// The unique supplied module exporting the exact module scope, if it also
/// exports the exact library scope exactly once. O(log D) per weak row.
fn absence_scope(
    scopes: &[(DeclarationKind, u32, u16, usize)],
    key: Identity<'_>,
) -> Result<Option<usize>, Error> {
    let (module_rank, module_version, library_rank, library_version) = key.scope();
    let modules = cost::equal_range(scopes, |&(k, r, v, _)| {
        Ok((k, r, v).cmp(&(DeclarationKind::ModuleExport, module_rank, module_version)))
    })?;
    let [(_, _, _, module)] = scopes[modules] else {
        return Ok(None);
    };
    let libraries = cost::equal_range(scopes, |&(k, r, v, m)| {
        Ok((k, r, v, m).cmp(&(
            DeclarationKind::LibraryExport,
            library_rank,
            library_version,
            module,
        )))
    })?;
    Ok((libraries.len() == 1).then_some(module))
}
fn provider_compare(
    a: &Declaration<'_>,
    b: &Declaration<'_>,
    versions: bool,
    w: &mut Work,
) -> Result<Ordering, Error> {
    // DT_NEEDED/SONAME and console module declarations are disjoint namespaces.
    let elf =
        |d: &Declaration<'_>| matches!(d.kind, DeclarationKind::Needed | DeclarationKind::Soname);
    let order = elf(a).cmp(&elf(b));
    if !order.is_eq() {
        return Ok(order);
    }
    let order = w.compare(a.name, b.name)?;
    if !order.is_eq() || !versions || elf(a) {
        return Ok(order);
    }
    Ok(a.version.cmp(&b.version))
}

#[cfg(test)]
pub(in crate::container) fn assert_budget_lifetimes(plan: &SparseProcessPlan<'_>) {
    let mut w = Work::new(Limits::default());
    let report = analyze_budgeted(plan, &mut w).unwrap();
    let cap = w.limits.workspace;
    assert!(w.budget.reserve(cap).is_err());
    let work = w.usage.name_bytes;
    drop(report);
    assert!(w.budget.reserve(cap).is_ok());
    assert_eq!(w.usage.name_bytes, work);
    let mut w = Work::new(Limits {
        name_bytes: 100,
        ..Default::default()
    });
    assert_eq!(analyze_budgeted(plan, &mut w).unwrap_err(), Error::Limit);
    assert!(w.usage.allocations > 0);
    assert!(w.usage.name_bytes > 0);
    assert!(w.budget.reserve(cap).is_ok());
    let mut w = Work::new(Limits {
        symbols: 0,
        ..Default::default()
    });
    assert_eq!(analyze_budgeted(plan, &mut w).unwrap_err(), Error::Limit);
    assert_eq!(w.usage.allocations, 0);
    assert_eq!(w.usage.name_bytes, 0);
}
