use super::*;
use crate::container::sparse::Role;
use crate::container::test_fixtures::{Spec, bytes, checked};
#[test]
fn module_and_relocation_growth_have_bounded_accounting_and_exact_outputs() {
    for (modules, records) in [
        (2, 0),
        (2, 64),
        (2, 1024),
        (8, 64),
        (8, 1024),
        (64, 64),
        (64, 1024),
        (2, 500_000),
    ] {
        let mut spec = Spec::provider();
        spec.relocs = vec![(8, 0); records];
        let inputs: Vec<_> = (0..modules)
            .map(|i| bytes(&spec, if i == 0 { Role::Main } else { Role::Shared }))
            .collect();
        let begin = std::time::Instant::now();
        let image = checked(&inputs)
            .link_diagnostic(Default::default())
            .unwrap();
        let usage = image.usage();
        assert_eq!(usage.patches, modules * records);
        assert_eq!(usage.mappings, modules * 3);
        assert_eq!(image.memory().stats().unwrap().backings, modules * 2);
        for module in image.plan().modules() {
            let relocations = module.metadata().relocations();
            for record in relocations.first().into_iter().chain(relocations.last()) {
                let bias = module.layout().placement().bias;
                let mut out = [0; 8];
                image
                    .memory()
                    .read_exact(GuestVa(bias + record.target), &mut out)
                    .unwrap();
                assert_eq!(u64::from_le_bytes(out), bias);
            }
        }
        eprintln!(
            "link growth modules={modules} relocations={} accounted_workspace={} mappings={} elapsed_us={}",
            modules * records,
            usage.workspace_bound,
            usage.mappings,
            begin.elapsed().as_micros()
        );
        image.close().unwrap();
    }
}
