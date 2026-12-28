# Local runtime examples

Choose the [HTTP setup](http/README.md) for separate speech, vision and voice services or the [realtime setup](omni/README.md) for a continuous session.

The HTTP example uses `kind = "openai-compat"`. A loopback address alone does not give that route a free tariff. A local `kind = "seppia"` route qualifies as `FreeLocal` when that is the engine you run. With `max_session_micro_usd = 0`, check every active route before starting.
