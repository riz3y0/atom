pub(super) fn start(ui: &mut Ui, rates: [u64; 6], duration: Duration) {
    ui.items.push(Item::new(Kind::User("/selftest · simulate a model calling fake tools at 1–100,000 TPS".into())));
    ui.items.push(Item::streaming(Kind::Text("Fake model: starting visible tool-call simulation. No API or network calls.\n".into())));
    ui.status = "simulating fake model tool calls".into();
    for target in rates {
        let total_calls = target.saturating_mul(duration.as_secs().max(1));
        let start = Instant::now();
        for n in 0..total_calls {
            let id = format!("sim-{target}-{n}");
            let input = serde_json::json!({"fake_model":"atom-selftest","call":n,"target_tps":target});
            ui.call(target, id.clone(), "fake_tool".into(), input, None, None);
            if let Some(item) = ui.tool(&id) {
                if let Kind::Tool { done, .. } = &mut item.kind { *done = Some((true, "simulated result".into())); }
            }
            let deadline = start + Duration::from_nanos((n as u128 + 1).saturating_mul(1_000_000_000).checked_div(target.max(1) as u128).unwrap_or(0) as u64);
            while Instant::now() < deadline { thread::yield_now(); }
        }
        let elapsed = start.elapsed();
        let measured = total_calls as f64 / elapsed.as_secs_f64();
        ui.items.push(Item::new(Kind::Text(format!("\nFake model complete · target {target} TPS · {total_calls} tool calls · measured {measured:.0} TPS · {elapsed:.2?}\n"))));
    }
    ui.items.push(Item::new(Kind::Text("\nSelftest complete. Calls and results above are simulated; no model/API was contacted.\n".into())));
    ui.running = false;
    ui.status = "selftest complete".into();
}
