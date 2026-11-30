# Build Event Service through event forwarding

`check.py` runs buck2 with `buck2-bes-forwarder` (`app/buck2_bes`) as the daemon's event
forwarding helper, against `fake_bes_server.py`, and checks that the helper gets each
triggered command's header, events and result, and that the server receives a complete
invocation for each: a build that succeeds, one that fails and a test run. A command whose
client does not set the trigger starts no helper.

```sh
python3 examples/bes_forwarder/check.py --buck2 <buck2> --helper <buck2-bes-forwarder>
```

The project, `fake_bes_server.py` and `bes_check.py` are copies of `examples/bes`'s, from the
in-daemon sink's check, so this check runs without that sink. It writes `.bucksettings.toml`
and the `bes-forwarder` link here, and removes them when the checks pass.
