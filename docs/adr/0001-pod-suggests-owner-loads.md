# The virtual pod suggests model placement; the owner loads

The virtual pod could load models onto members' machines by itself when requests wait too long. We chose to have it only suggest ("Load it" / "Not now", at most one suggestion per machine per hour, hidden for 7 days after "Not now"), because a model download uses a member's disk, bandwidth and memory, and members joined to share spare capacity, not to hand over control of their computer. Automatic loading can be added later behind an owner switch; taking it away after members rely on it would be harder.
