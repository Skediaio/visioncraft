# Decisions

What was decided for VisionCraft, why, what was rejected instead, and when to look at it again.
One dated section per decision, newest first.

## Skinned items stay out of the cached far shadow cascade and out of the snow cover map

*Decided 30 November 2026 (v14), agreed with GameCraft; the snow cover map added the same day
on the lane's review (v14c).*

**What.** A skinned item (`Renderer::add_skinned_item`: a character posed on the GPU by a joint
palette per instance, `set_instance_palette`) casts a shadow into every cascade but the cached
far one. With the default camera and the 80 m shadow distance, that is up to 24 m from the eye at
HIGH and ULTRA (four cascades, splits at 4.4, 10.3 and 24 m) and up to 21 m at MEDIUM and LOW
(two cascades, the first to 21.4 m). Beyond that a walking character has no shadow. The item is
in no snow cover map either (the top-down depth map of what stands over the ground round the
eye, which keeps the snow off the ground under things): a character leaves the snow under it
as it was.

**Why.** Both maps are kept from frame to frame and drawn again only when something reaches
into them: the far cascade when the camera leaves its margin, the sun moves or the scene
changes; the cover map when something over its square moves. It is the expensive cascade (its
map holds the whole scene), and the cover map is drawn for every frame a mover crosses its
square. A character's palette changes with every frame it animates, so a skinned item in either
map would have it redrawn every animated frame. At far-cascade distance a character's shadow is
a few texels wide, and the dry patch of ground under a character is a metre or two, under its
own feet.

**Rejected.** Drawing skinned items into the far map or the cover map every frame (the map's
cost on every animated frame); redrawing every n-th frame for them (a shadow or a dry patch that
trails a walking character).

**Revisit when** playtests show a missing far shadow that matters (a large creature, a low sun
throwing a long shadow), or when a stand-in caster of a few unskinned blobs, as trees have
(`set_item_shadow_caster`), could shadow at distance; and when a character that stands still
for a while should clear the snow under it (the cover map could take a skinned item whose
palette did not change since the last time it was drawn).
