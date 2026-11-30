# Decisions

What was decided for VisionCraft, why, what was rejected instead, and when to look at it again.
One dated section per decision, newest first.

## Skinned items stay out of the cached far shadow cascade

*Decided 30 November 2026 (v14), agreed with GameCraft.*

**What.** A skinned item (`Renderer::add_skinned_item`: a character posed on the GPU by a joint
palette per instance, `set_instance_palette`) casts a shadow into every cascade but the cached
far one. With the default camera and the 80 m shadow distance, that is up to 24 m from the eye at
HIGH and ULTRA (four cascades, splits at 4.4, 10.3 and 24 m) and up to 21 m at MEDIUM and LOW
(two cascades, the first to 21.4 m). Beyond that a walking character has no shadow.

**Why.** The far cascade is the expensive one (its map holds the whole scene), so it is cached:
it is drawn again only when the camera leaves its margin, the sun moves or the scene changes. A
character's palette changes with every frame it animates, so a skinned item in that map would
have it redrawn every frame. At that distance a character's shadow is a few texels wide.

**Rejected.** Drawing skinned items into the far map every frame (the far map's cost on every
animated frame); redrawing it every n-th frame for them (a shadow that trails a walking
character).

**Revisit when** playtests show a missing far shadow that matters (a large creature, a low sun
throwing a long shadow), or when a stand-in caster of a few unskinned blobs, as trees have
(`set_item_shadow_caster`), could shadow at distance.
