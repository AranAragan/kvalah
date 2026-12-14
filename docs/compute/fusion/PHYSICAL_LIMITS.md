# Local compute limits

In Desktop, open Devices with Compute enabled. Edit daily hours (1–24, including fractions), CPU and GPU targets (0–100 in steps of five). Confirm extended limits for more than 12 hours or over 50% on either processor. Apply, then check the saved values. A stale revision must be reloaded. Presets keep the time budget. A zero target blocks workloads requiring that resource. Participation and consent are separate actions.

New profiles start at four hours and ten percent per processor. A daily budget is a ceiling on elapsed time and includes waits during a job. Increasing it preserves elapsed time. The GPU target controls rest between steps. CPU thread allowances depend on the workload. Some physical sidecars already use only one thread. Neither value promises instantaneous utilization or caps electrical power.

## Operator-enrolled physical lab

The local operator uses a separate, marked private lab authority with the existing launcher and an absolute disposable lab profile. The profile must be bound to the same pool. Check the current revision, then supply that revision, hours, CPU and GPU explicitly. For example, on a fresh authority opted into a 24-hour ceiling and 25% targets:

```text
kvalah-desktop <lab-profile> --lab-limits
kvalah-desktop <lab-profile> --lab-limits 0 24 25 25
kvalah-desktop <lab-profile> --lab-limits
```

With revision 1, use `--lab-limits 1 4 10 10` to restore the default numeric limits. Apply separately on each lab host while quiescent. Never replace an authority or edit its ledger. An active or unconfirmed owner blocks updates. If settings are malformed the worker fails closed. Jobs cannot set these fields or change memory, temperature, activity or power checks. Check the signed budget on each physical receipt. Older builds do not read this setting. Desktop user settings are independent of this lab override.

On Apple Silicon, Desktop polls the [system thermal state](https://developer.apple.com/documentation/foundation/processinfo/thermalstate-swift.property). This is a categorical sensor. Only a nominal reading permits background work. Unknown, fair, serious and critical readings block dispatch. The signed stage receipt records the state checked before returning the result. Windows physical stages retain their numerical temperature limit and hysteresis.
