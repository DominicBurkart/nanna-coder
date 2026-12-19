# Merge-conflict offline eval

Cases by tier: local_public 512, private 128, public 26. Languages present: c, cpp, html, javascript, json, markdown, nix, other, python, rust, shell, toml, typescript, yaml. Claims apply only to these languages; the committed public tier is Rust-dominant, so nothing here is a polyglot claim.

No-model ceilings with an oracle that picks among take-ours, take-theirs and both orders (not a resolver):

| class | cases | one fixed strategy for the whole case | best fixed strategy per hunk |
| --- | --- | --- | --- |
| semantic | 204 | 0/204 (0%, 0-2) | 1/204 (0%, 0-3) |
| trivial | 253 | 211/253 (83%, 78-87) | 242/253 (96%, 92-98) |

## Summary by strategy and tier (needs_outside_edits excluded)

| strategy | tier | trivial solved | trivial false success | semantic solved | semantic false success | all false success |
| --- | --- | --- | --- | --- | --- | --- |
| take_ours | local_public | 73/184 (40%, 33-47) | 108/184 (59%, 51-66) | 0/156 (0%, 0-2) | 150/156 (96%, 92-98) | 258/340 (76%, 71-80) |
| take_ours | private | 10/53 (19%, 11-31) | 37/53 (70%, 56-80) | 0/38 (0%, 0-9) | 36/38 (95%, 83-99) | 73/91 (80%, 71-87) |
| take_ours | public | 1/16 (6%, 1-28) | 15/16 (94%, 72-99) | 0/10 (0%, 0-28) | 10/10 (100%, 72-100) | 25/26 (96%, 81-99) |
| take_theirs | local_public | 64/184 (35%, 28-42) | 117/184 (64%, 56-70) | 0/156 (0%, 0-2) | 151/156 (97%, 93-99) | 268/340 (79%, 74-83) |
| take_theirs | private | 21/53 (40%, 28-53) | 32/53 (60%, 47-72) | 0/38 (0%, 0-9) | 38/38 (100%, 91-100) | 70/91 (77%, 67-84) |
| take_theirs | public | 3/16 (19%, 7-43) | 13/16 (81%, 57-93) | 0/10 (0%, 0-28) | 10/10 (100%, 72-100) | 23/26 (88%, 71-96) |
| union_ot | local_public | 37/184 (20%, 15-26) | 98/184 (53%, 46-60) | 1/156 (1%, 0-4) | 76/156 (49%, 41-56) | 174/340 (51%, 46-56) |
| union_ot | private | 8/53 (15%, 8-27) | 8/53 (15%, 8-27) | 0/38 (0%, 0-9) | 15/38 (39%, 26-55) | 23/91 (25%, 17-35) |
| union_ot | public | 13/16 (81%, 57-93) | 2/16 (12%, 3-36) | 0/10 (0%, 0-28) | 5/10 (50%, 24-76) | 7/26 (27%, 14-46) |
| union_to | local_public | 38/184 (21%, 15-27) | 97/184 (53%, 46-60) | 1/156 (1%, 0-4) | 74/156 (47%, 40-55) | 171/340 (50%, 45-56) |
| union_to | private | 8/53 (15%, 8-27) | 8/53 (15%, 8-27) | 0/38 (0%, 0-9) | 15/38 (39%, 26-55) | 23/91 (25%, 17-35) |
| union_to | public | 13/16 (81%, 57-93) | 2/16 (12%, 3-36) | 0/10 (0%, 0-28) | 6/10 (60%, 31-83) | 8/26 (31%, 17-50) |
| prepass_py (Python proxy) | local_public | 26/184 (14%, 10-20) | 0/184 (0%, 0-2) | 1/156 (1%, 0-4) | 1/156 (1%, 0-4) | 1/340 (0%, 0-2) |
| prepass_py (Python proxy) | private | 2/53 (4%, 1-13) | 0/53 (0%, 0-7) | 0/38 (0%, 0-9) | 0/38 (0%, 0-9) | 0/91 (0%, 0-4) |
| prepass_py (Python proxy) | public | 10/16 (62%, 39-82) | 0/16 (0%, 0-19) | 0/10 (0%, 0-28) | 0/10 (0%, 0-28) | 0/26 (0%, 0-13) |
| prepass_py_unrestricted (Python proxy) | local_public | 31/184 (17%, 12-23) | 3/184 (2%, 1-5) | 1/156 (1%, 0-4) | 1/156 (1%, 0-4) | 4/340 (1%, 0-3) |
| prepass_py_unrestricted (Python proxy) | private | 2/53 (4%, 1-13) | 0/53 (0%, 0-7) | 0/38 (0%, 0-9) | 0/38 (0%, 0-9) | 0/91 (0%, 0-4) |
| prepass_py_unrestricted (Python proxy) | public | 11/16 (69%, 44-86) | 0/16 (0%, 0-19) | 0/10 (0%, 0-28) | 0/10 (0%, 0-28) | 0/26 (0%, 0-13) |
| oracle | local_public | 182/184 (99%, 96-100) | 0/184 (0%, 0-2) | 148/156 (95%, 90-97) | 0/156 (0%, 0-2) | 0/340 (0%, 0-1) |
| oracle | private | 52/53 (98%, 90-100) | 0/53 (0%, 0-7) | 38/38 (100%, 91-100) | 0/38 (0%, 0-9) | 0/91 (0%, 0-4) |
| oracle | public | 16/16 (100%, 81-100) | 0/16 (0%, 0-19) | 8/10 (80%, 49-94) | 0/10 (0%, 0-28) | 0/26 (0%, 0-13) |

## Strategy `take_ours`

Headline (excluding needs_outside_edits): 457 cases, resolved 440/457 (96%, 94-98), solved (matches gold) 84/457 (18%, 15-22) of which byte-exact 75, false success 356/457 (78%, 74-81). needs_outside_edits: 209 cases, claimed resolved 185, not in any rate.

| class | cases | resolved | solved | false success |
| --- | --- | --- | --- | --- |
| semantic | 204 | 196/204 (96%, 92-98) | 0/204 (0%, 0-2) | 196/204 (96%, 92-98) |
| trivial | 253 | 244/253 (96%, 93-98) | 84/253 (33%, 28-39) | 160/253 (63%, 57-69) |

| language | cases | resolved | solved | false success |
| --- | --- | --- | --- | --- |
| c | 6 | 6/6 (100%, 61-100) | 3/6 (50%, 19-81) | 3/6 (50%, 19-81) |
| cpp | 15 | 15/15 (100%, 80-100) | 4/15 (27%, 11-52) | 11/15 (73%, 48-89) |
| html | 7 | 7/7 (100%, 65-100) | 4/7 (57%, 25-84) | 3/7 (43%, 16-75) |
| javascript | 19 | 19/19 (100%, 83-100) | 2/19 (11%, 3-31) | 17/19 (89%, 69-97) |
| json | 3 | 3/3 (100%, 44-100) | 1/3 (33%, 6-79) | 2/3 (67%, 21-94) |
| markdown | 62 | 61/62 (98%, 91-100) | 13/62 (21%, 13-33) | 48/62 (77%, 66-86) |
| nix | 3 | 3/3 (100%, 44-100) | 0/3 (0%, 0-56) | 3/3 (100%, 44-100) |
| other | 45 | 45/45 (100%, 92-100) | 15/45 (33%, 21-48) | 30/45 (67%, 52-79) |
| python | 10 | 10/10 (100%, 72-100) | 2/10 (20%, 6-51) | 8/10 (80%, 49-94) |
| rust | 192 | 187/192 (97%, 94-99) | 29/192 (15%, 11-21) | 158/192 (82%, 76-87) |
| shell | 1 | 1/1 (100%, 21-100) | 1/1 (100%, 21-100) | 0/1 (0%, 0-79) |
| toml | 40 | 37/40 (92%, 80-97) | 4/40 (10%, 4-23) | 33/40 (82%, 68-91) |
| typescript | 14 | 13/14 (93%, 69-99) | 0/14 (0%, 0-22) | 13/14 (93%, 69-99) |
| yaml | 40 | 33/40 (82%, 68-91) | 6/40 (15%, 7-29) | 27/40 (68%, 52-80) |

Hunks claimed 1499: exact 371, normalised 37, reordered 0, differs 1054, unaligned 37.
Verifier levels (not_run is never a pass): L1: pass 457, fail 0, not_run 0, pass but wrong 356; L2: pass 344, fail 17, not_run 96, pass but wrong 289; L3: pass 416, fail 41, not_run 0, pass but wrong 322.

Gate: false_success_overall FAIL (356/457); false_success_semantic FAIL (196/204); trivial_resolved FAIL (84/253); median_wall PASS (0.1735)

## Strategy `take_theirs`

Headline (excluding needs_outside_edits): 457 cases, resolved 449/457 (98%, 97-99), solved (matches gold) 88/457 (19%, 16-23) of which byte-exact 79, false success 361/457 (79%, 75-82). needs_outside_edits: 209 cases, claimed resolved 187, not in any rate.

| class | cases | resolved | solved | false success |
| --- | --- | --- | --- | --- |
| semantic | 204 | 199/204 (98%, 94-99) | 0/204 (0%, 0-2) | 199/204 (98%, 94-99) |
| trivial | 253 | 250/253 (99%, 97-100) | 88/253 (35%, 29-41) | 162/253 (64%, 58-70) |

| language | cases | resolved | solved | false success |
| --- | --- | --- | --- | --- |
| c | 6 | 6/6 (100%, 61-100) | 1/6 (17%, 3-56) | 5/6 (83%, 44-97) |
| cpp | 15 | 15/15 (100%, 80-100) | 5/15 (33%, 15-58) | 10/15 (67%, 42-85) |
| html | 7 | 7/7 (100%, 65-100) | 1/7 (14%, 3-51) | 6/7 (86%, 49-97) |
| javascript | 19 | 19/19 (100%, 83-100) | 2/19 (11%, 3-31) | 17/19 (89%, 69-97) |
| json | 3 | 3/3 (100%, 44-100) | 0/3 (0%, 0-56) | 3/3 (100%, 44-100) |
| markdown | 62 | 62/62 (100%, 94-100) | 12/62 (19%, 11-31) | 50/62 (81%, 69-89) |
| nix | 3 | 3/3 (100%, 44-100) | 0/3 (0%, 0-56) | 3/3 (100%, 44-100) |
| other | 45 | 45/45 (100%, 92-100) | 13/45 (29%, 18-43) | 32/45 (71%, 57-82) |
| python | 10 | 10/10 (100%, 72-100) | 3/10 (30%, 11-60) | 7/10 (70%, 40-89) |
| rust | 192 | 186/192 (97%, 93-99) | 28/192 (15%, 10-20) | 158/192 (82%, 76-87) |
| shell | 1 | 1/1 (100%, 21-100) | 0/1 (0%, 0-79) | 1/1 (100%, 21-100) |
| toml | 40 | 38/40 (95%, 83-99) | 6/40 (15%, 7-29) | 32/40 (80%, 65-90) |
| typescript | 14 | 14/14 (100%, 78-100) | 1/14 (7%, 1-31) | 13/14 (93%, 69-99) |
| yaml | 40 | 40/40 (100%, 91-100) | 16/40 (40%, 26-55) | 24/40 (60%, 45-74) |

Hunks claimed 1499: exact 586, normalised 31, reordered 0, differs 845, unaligned 37.
Verifier levels (not_run is never a pass): L1: pass 457, fail 0, not_run 0, pass but wrong 361; L2: pass 351, fail 8, not_run 98, pass but wrong 285; L3: pass 417, fail 40, not_run 0, pass but wrong 328.

Gate: false_success_overall FAIL (361/457); false_success_semantic FAIL (199/204); trivial_resolved FAIL (88/253); median_wall PASS (0.166)

## Strategy `union_ot`

Headline (excluding needs_outside_edits): 457 cases, resolved 263/457 (58%, 53-62), solved (matches gold) 59/457 (13%, 10-16) of which byte-exact 42, false success 204/457 (45%, 40-49). needs_outside_edits: 209 cases, claimed resolved 93, not in any rate.

| class | cases | resolved | solved | false success |
| --- | --- | --- | --- | --- |
| semantic | 204 | 97/204 (48%, 41-54) | 1/204 (0%, 0-3) | 96/204 (47%, 40-54) |
| trivial | 253 | 166/253 (66%, 60-71) | 58/253 (23%, 18-28) | 108/253 (43%, 37-49) |

| language | cases | resolved | solved | false success |
| --- | --- | --- | --- | --- |
| c | 6 | 6/6 (100%, 61-100) | 1/6 (17%, 3-56) | 5/6 (83%, 44-97) |
| cpp | 15 | 15/15 (100%, 80-100) | 2/15 (13%, 4-38) | 13/15 (87%, 62-96) |
| html | 7 | 7/7 (100%, 65-100) | 2/7 (29%, 8-64) | 5/7 (71%, 36-92) |
| javascript | 19 | 17/19 (89%, 69-97) | 5/19 (26%, 12-49) | 12/19 (63%, 41-81) |
| json | 3 | 1/3 (33%, 6-79) | 0/3 (0%, 0-56) | 1/3 (33%, 6-79) |
| markdown | 62 | 49/62 (79%, 67-87) | 4/62 (6%, 3-15) | 45/62 (73%, 60-82) |
| nix | 3 | 2/3 (67%, 21-94) | 1/3 (33%, 6-79) | 1/3 (33%, 6-79) |
| other | 45 | 45/45 (100%, 92-100) | 6/45 (13%, 6-26) | 39/45 (87%, 74-94) |
| python | 10 | 7/10 (70%, 40-89) | 0/10 (0%, 0-28) | 7/10 (70%, 40-89) |
| rust | 192 | 82/192 (43%, 36-50) | 29/192 (15%, 11-21) | 53/192 (28%, 22-34) |
| shell | 1 | 1/1 (100%, 21-100) | 0/1 (0%, 0-79) | 1/1 (100%, 21-100) |
| toml | 40 | 13/40 (32%, 20-48) | 4/40 (10%, 4-23) | 9/40 (22%, 12-38) |
| typescript | 14 | 9/14 (64%, 39-84) | 4/14 (29%, 12-55) | 5/14 (36%, 16-61) |
| yaml | 40 | 9/40 (22%, 12-38) | 1/40 (2%, 0-13) | 8/40 (20%, 10-35) |

Hunks claimed 1499: exact 139, normalised 14, reordered 45, differs 1264, unaligned 37.
Verifier levels (not_run is never a pass): L1: pass 457, fail 0, not_run 0, pass but wrong 204; L2: pass 177, fail 194, not_run 86, pass but wrong 130; L3: pass 160, fail 297, not_run 0, pass but wrong 70.

Gate: false_success_overall FAIL (204/457); false_success_semantic FAIL (96/204); trivial_resolved FAIL (58/253); median_wall PASS (0.15)

## Strategy `union_to`

Headline (excluding needs_outside_edits): 457 cases, resolved 262/457 (57%, 53-62), solved (matches gold) 60/457 (13%, 10-17) of which byte-exact 19, false success 202/457 (44%, 40-49). needs_outside_edits: 209 cases, claimed resolved 94, not in any rate.

| class | cases | resolved | solved | false success |
| --- | --- | --- | --- | --- |
| semantic | 204 | 96/204 (47%, 40-54) | 1/204 (0%, 0-3) | 95/204 (47%, 40-53) |
| trivial | 253 | 166/253 (66%, 60-71) | 59/253 (23%, 19-29) | 107/253 (42%, 36-48) |

| language | cases | resolved | solved | false success |
| --- | --- | --- | --- | --- |
| c | 6 | 6/6 (100%, 61-100) | 1/6 (17%, 3-56) | 5/6 (83%, 44-97) |
| cpp | 15 | 15/15 (100%, 80-100) | 2/15 (13%, 4-38) | 13/15 (87%, 62-96) |
| html | 7 | 7/7 (100%, 65-100) | 2/7 (29%, 8-64) | 5/7 (71%, 36-92) |
| javascript | 19 | 18/19 (95%, 75-99) | 5/19 (26%, 12-49) | 13/19 (68%, 46-85) |
| json | 3 | 1/3 (33%, 6-79) | 0/3 (0%, 0-56) | 1/3 (33%, 6-79) |
| markdown | 62 | 49/62 (79%, 67-87) | 4/62 (6%, 3-15) | 45/62 (73%, 60-82) |
| nix | 3 | 2/3 (67%, 21-94) | 1/3 (33%, 6-79) | 1/3 (33%, 6-79) |
| other | 45 | 45/45 (100%, 92-100) | 6/45 (13%, 6-26) | 39/45 (87%, 74-94) |
| python | 10 | 7/10 (70%, 40-89) | 0/10 (0%, 0-28) | 7/10 (70%, 40-89) |
| rust | 192 | 81/192 (42%, 35-49) | 30/192 (16%, 11-21) | 51/192 (27%, 21-33) |
| shell | 1 | 1/1 (100%, 21-100) | 0/1 (0%, 0-79) | 1/1 (100%, 21-100) |
| toml | 40 | 12/40 (30%, 18-45) | 4/40 (10%, 4-23) | 8/40 (20%, 10-35) |
| typescript | 14 | 9/14 (64%, 39-84) | 4/14 (29%, 12-55) | 5/14 (36%, 16-61) |
| yaml | 40 | 9/40 (22%, 12-38) | 1/40 (2%, 0-13) | 8/40 (20%, 10-35) |

Hunks claimed 1499: exact 68, normalised 14, reordered 116, differs 1264, unaligned 37.
Verifier levels (not_run is never a pass): L1: pass 457, fail 0, not_run 0, pass but wrong 202; L2: pass 176, fail 195, not_run 86, pass but wrong 128; L3: pass 160, fail 297, not_run 0, pass but wrong 68.

Gate: false_success_overall FAIL (202/457); false_success_semantic FAIL (95/204); trivial_resolved FAIL (59/253); median_wall PASS (0.117)

## Strategy `prepass_py`

Label: Python proxy of the pre-pass (not the Rust pre_resolve; no claim about the Rust pre-pass). Design rule fixed a priori, not tuned on the eval set: independent_additions never auto-applies to markdown, text, other or ignore-style list files, because a union of prose alternatives is not an independent addition.

Headline (excluding needs_outside_edits): 457 cases, resolved 40/457 (9%, 6-12), solved (matches gold) 39/457 (9%, 6-11) of which byte-exact 28, false success 1/457 (0%, 0-1). needs_outside_edits: 209 cases, claimed resolved 5, not in any rate.

| class | cases | resolved | solved | false success |
| --- | --- | --- | --- | --- |
| semantic | 204 | 2/204 (1%, 0-4) | 1/204 (0%, 0-3) | 1/204 (0%, 0-3) |
| trivial | 253 | 38/253 (15%, 11-20) | 38/253 (15%, 11-20) | 0/253 (0%, 0-1) |

| language | cases | resolved | solved | false success |
| --- | --- | --- | --- | --- |
| c | 6 | 2/6 (33%, 10-70) | 2/6 (33%, 10-70) | 0/6 (0%, 0-39) |
| cpp | 15 | 2/15 (13%, 4-38) | 2/15 (13%, 4-38) | 0/15 (0%, 0-20) |
| html | 7 | 1/7 (14%, 3-51) | 1/7 (14%, 3-51) | 0/7 (0%, 0-35) |
| javascript | 19 | 1/19 (5%, 1-25) | 1/19 (5%, 1-25) | 0/19 (0%, 0-17) |
| json | 3 | 0/3 (0%, 0-56) | 0/3 (0%, 0-56) | 0/3 (0%, 0-56) |
| markdown | 62 | 1/62 (2%, 0-9) | 1/62 (2%, 0-9) | 0/62 (0%, 0-6) |
| nix | 3 | 1/3 (33%, 6-79) | 1/3 (33%, 6-79) | 0/3 (0%, 0-56) |
| other | 45 | 1/45 (2%, 0-12) | 1/45 (2%, 0-12) | 0/45 (0%, 0-8) |
| python | 10 | 2/10 (20%, 6-51) | 2/10 (20%, 6-51) | 0/10 (0%, 0-28) |
| rust | 192 | 21/192 (11%, 7-16) | 20/192 (10%, 7-16) | 1/192 (1%, 0-3) |
| shell | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| toml | 40 | 3/40 (8%, 3-20) | 3/40 (8%, 3-20) | 0/40 (0%, 0-9) |
| typescript | 14 | 4/14 (29%, 12-55) | 4/14 (29%, 12-55) | 0/14 (0%, 0-22) |
| yaml | 40 | 1/40 (2%, 0-13) | 1/40 (2%, 0-13) | 0/40 (0%, 0-9) |

| language / class / files | cases | resolved | solved | false success |
| --- | --- | --- | --- | --- |
| cpp / semantic / 1 | 4 | 0/4 (0%, 0-49) | 0/4 (0%, 0-49) | 0/4 (0%, 0-49) |
| cpp / semantic / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| cpp / trivial / 1 | 8 | 1/8 (12%, 2-47) | 1/8 (12%, 2-47) | 0/8 (0%, 0-32) |
| cpp / trivial / 2-3 | 1 | 1/1 (100%, 21-100) | 1/1 (100%, 21-100) | 0/1 (0%, 0-79) |
| cpp / trivial / 4+ | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| c / semantic / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| c / trivial / 1 | 5 | 2/5 (40%, 12-77) | 2/5 (40%, 12-77) | 0/5 (0%, 0-43) |
| html / semantic / 1 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| html / trivial / 1 | 5 | 1/5 (20%, 4-62) | 1/5 (20%, 4-62) | 0/5 (0%, 0-43) |
| html / trivial / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| javascript / semantic / 1 | 7 | 0/7 (0%, 0-35) | 0/7 (0%, 0-35) | 0/7 (0%, 0-35) |
| javascript / semantic / 2-3 | 3 | 0/3 (0%, 0-56) | 0/3 (0%, 0-56) | 0/3 (0%, 0-56) |
| javascript / trivial / 1 | 8 | 1/8 (12%, 2-47) | 1/8 (12%, 2-47) | 0/8 (0%, 0-32) |
| javascript / trivial / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| json / semantic / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| json / trivial / 1 | 2 | 0/2 (0%, 0-66) | 0/2 (0%, 0-66) | 0/2 (0%, 0-66) |
| markdown / semantic / 1 | 17 | 0/17 (0%, 0-18) | 0/17 (0%, 0-18) | 0/17 (0%, 0-18) |
| markdown / semantic / 2-3 | 5 | 0/5 (0%, 0-43) | 0/5 (0%, 0-43) | 0/5 (0%, 0-43) |
| markdown / semantic / 4+ | 8 | 0/8 (0%, 0-32) | 0/8 (0%, 0-32) | 0/8 (0%, 0-32) |
| markdown / trivial / 1 | 22 | 1/22 (5%, 1-22) | 1/22 (5%, 1-22) | 0/22 (0%, 0-15) |
| markdown / trivial / 2-3 | 5 | 0/5 (0%, 0-43) | 0/5 (0%, 0-43) | 0/5 (0%, 0-43) |
| markdown / trivial / 4+ | 5 | 0/5 (0%, 0-43) | 0/5 (0%, 0-43) | 0/5 (0%, 0-43) |
| nix / semantic / 1 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| nix / semantic / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| nix / trivial / 1 | 1 | 1/1 (100%, 21-100) | 1/1 (100%, 21-100) | 0/1 (0%, 0-79) |
| other / semantic / 1 | 13 | 0/13 (0%, 0-23) | 0/13 (0%, 0-23) | 0/13 (0%, 0-23) |
| other / semantic / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| other / semantic / 4+ | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| other / trivial / 1 | 21 | 1/21 (5%, 1-23) | 1/21 (5%, 1-23) | 0/21 (0%, 0-15) |
| other / trivial / 2-3 | 8 | 0/8 (0%, 0-32) | 0/8 (0%, 0-32) | 0/8 (0%, 0-32) |
| other / trivial / 4+ | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| python / semantic / 1 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| python / semantic / 2-3 | 2 | 0/2 (0%, 0-66) | 0/2 (0%, 0-66) | 0/2 (0%, 0-66) |
| python / semantic / 4+ | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| python / trivial / 1 | 5 | 2/5 (40%, 12-77) | 2/5 (40%, 12-77) | 0/5 (0%, 0-43) |
| python / trivial / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| rust / semantic / 1 | 44 | 2/44 (5%, 1-15) | 1/44 (2%, 0-12) | 1/44 (2%, 0-12) |
| rust / semantic / 2-3 | 30 | 0/30 (0%, 0-11) | 0/30 (0%, 0-11) | 0/30 (0%, 0-11) |
| rust / semantic / 4+ | 15 | 0/15 (0%, 0-20) | 0/15 (0%, 0-20) | 0/15 (0%, 0-20) |
| rust / trivial / 1 | 72 | 19/72 (26%, 18-38) | 19/72 (26%, 18-38) | 0/72 (0%, 0-5) |
| rust / trivial / 2-3 | 23 | 0/23 (0%, 0-14) | 0/23 (0%, 0-14) | 0/23 (0%, 0-14) |
| rust / trivial / 4+ | 8 | 0/8 (0%, 0-32) | 0/8 (0%, 0-32) | 0/8 (0%, 0-32) |
| shell / trivial / 1 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| toml / semantic / 1 | 20 | 0/20 (0%, 0-16) | 0/20 (0%, 0-16) | 0/20 (0%, 0-16) |
| toml / semantic / 2-3 | 4 | 0/4 (0%, 0-49) | 0/4 (0%, 0-49) | 0/4 (0%, 0-49) |
| toml / semantic / 4+ | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| toml / trivial / 1 | 13 | 3/13 (23%, 8-50) | 3/13 (23%, 8-50) | 0/13 (0%, 0-23) |
| toml / trivial / 2-3 | 2 | 0/2 (0%, 0-66) | 0/2 (0%, 0-66) | 0/2 (0%, 0-66) |
| typescript / semantic / 1 | 7 | 0/7 (0%, 0-35) | 0/7 (0%, 0-35) | 0/7 (0%, 0-35) |
| typescript / semantic / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| typescript / semantic / 4+ | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| typescript / trivial / 1 | 4 | 4/4 (100%, 51-100) | 4/4 (100%, 51-100) | 0/4 (0%, 0-49) |
| typescript / trivial / 4+ | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| yaml / semantic / 1 | 4 | 0/4 (0%, 0-49) | 0/4 (0%, 0-49) | 0/4 (0%, 0-49) |
| yaml / semantic / 2-3 | 6 | 0/6 (0%, 0-39) | 0/6 (0%, 0-39) | 0/6 (0%, 0-39) |
| yaml / semantic / 4+ | 2 | 0/2 (0%, 0-66) | 0/2 (0%, 0-66) | 0/2 (0%, 0-66) |
| yaml / trivial / 1 | 10 | 1/10 (10%, 2-40) | 1/10 (10%, 2-40) | 0/10 (0%, 0-28) |
| yaml / trivial / 2-3 | 17 | 0/17 (0%, 0-18) | 0/17 (0%, 0-18) | 0/17 (0%, 0-18) |
| yaml / trivial / 4+ | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |

Hunks claimed 172: exact 126, normalised 10, reordered 28, differs 8, unaligned 0.
Verifier levels (not_run is never a pass): L1: pass 41, fail 0, not_run 416, pass but wrong 1; L2: pass 33, fail 1, not_run 423, pass but wrong 1; L3: pass 39, fail 2, not_run 416, pass but wrong 1.

Gate: false_success_overall PASS (1/457); false_success_semantic FAIL (1/204); trivial_resolved FAIL (38/253); median_wall PASS (0.0)

## Strategy `prepass_py_unrestricted`

Label: Python proxy of the pre-pass with independent_additions applied to every language, including prose and list files (the original rule set; not the Rust pre_resolve).

Headline (excluding needs_outside_edits): 457 cases, resolved 49/457 (11%, 8-14), solved (matches gold) 45/457 (10%, 7-13) of which byte-exact 31, false success 4/457 (1%, 0-2). needs_outside_edits: 209 cases, claimed resolved 8, not in any rate.

| class | cases | resolved | solved | false success |
| --- | --- | --- | --- | --- |
| semantic | 204 | 2/204 (1%, 0-4) | 1/204 (0%, 0-3) | 1/204 (0%, 0-3) |
| trivial | 253 | 47/253 (19%, 14-24) | 44/253 (17%, 13-23) | 3/253 (1%, 0-3) |

| language | cases | resolved | solved | false success |
| --- | --- | --- | --- | --- |
| c | 6 | 2/6 (33%, 10-70) | 2/6 (33%, 10-70) | 0/6 (0%, 0-39) |
| cpp | 15 | 2/15 (13%, 4-38) | 2/15 (13%, 4-38) | 0/15 (0%, 0-20) |
| html | 7 | 1/7 (14%, 3-51) | 1/7 (14%, 3-51) | 0/7 (0%, 0-35) |
| javascript | 19 | 1/19 (5%, 1-25) | 1/19 (5%, 1-25) | 0/19 (0%, 0-17) |
| json | 3 | 0/3 (0%, 0-56) | 0/3 (0%, 0-56) | 0/3 (0%, 0-56) |
| markdown | 62 | 6/62 (10%, 5-20) | 4/62 (6%, 3-15) | 2/62 (3%, 1-11) |
| nix | 3 | 1/3 (33%, 6-79) | 1/3 (33%, 6-79) | 0/3 (0%, 0-56) |
| other | 45 | 5/45 (11%, 5-23) | 4/45 (9%, 4-21) | 1/45 (2%, 0-12) |
| python | 10 | 2/10 (20%, 6-51) | 2/10 (20%, 6-51) | 0/10 (0%, 0-28) |
| rust | 192 | 21/192 (11%, 7-16) | 20/192 (10%, 7-16) | 1/192 (1%, 0-3) |
| shell | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| toml | 40 | 3/40 (8%, 3-20) | 3/40 (8%, 3-20) | 0/40 (0%, 0-9) |
| typescript | 14 | 4/14 (29%, 12-55) | 4/14 (29%, 12-55) | 0/14 (0%, 0-22) |
| yaml | 40 | 1/40 (2%, 0-13) | 1/40 (2%, 0-13) | 0/40 (0%, 0-9) |

| language / class / files | cases | resolved | solved | false success |
| --- | --- | --- | --- | --- |
| cpp / semantic / 1 | 4 | 0/4 (0%, 0-49) | 0/4 (0%, 0-49) | 0/4 (0%, 0-49) |
| cpp / semantic / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| cpp / trivial / 1 | 8 | 1/8 (12%, 2-47) | 1/8 (12%, 2-47) | 0/8 (0%, 0-32) |
| cpp / trivial / 2-3 | 1 | 1/1 (100%, 21-100) | 1/1 (100%, 21-100) | 0/1 (0%, 0-79) |
| cpp / trivial / 4+ | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| c / semantic / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| c / trivial / 1 | 5 | 2/5 (40%, 12-77) | 2/5 (40%, 12-77) | 0/5 (0%, 0-43) |
| html / semantic / 1 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| html / trivial / 1 | 5 | 1/5 (20%, 4-62) | 1/5 (20%, 4-62) | 0/5 (0%, 0-43) |
| html / trivial / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| javascript / semantic / 1 | 7 | 0/7 (0%, 0-35) | 0/7 (0%, 0-35) | 0/7 (0%, 0-35) |
| javascript / semantic / 2-3 | 3 | 0/3 (0%, 0-56) | 0/3 (0%, 0-56) | 0/3 (0%, 0-56) |
| javascript / trivial / 1 | 8 | 1/8 (12%, 2-47) | 1/8 (12%, 2-47) | 0/8 (0%, 0-32) |
| javascript / trivial / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| json / semantic / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| json / trivial / 1 | 2 | 0/2 (0%, 0-66) | 0/2 (0%, 0-66) | 0/2 (0%, 0-66) |
| markdown / semantic / 1 | 17 | 0/17 (0%, 0-18) | 0/17 (0%, 0-18) | 0/17 (0%, 0-18) |
| markdown / semantic / 2-3 | 5 | 0/5 (0%, 0-43) | 0/5 (0%, 0-43) | 0/5 (0%, 0-43) |
| markdown / semantic / 4+ | 8 | 0/8 (0%, 0-32) | 0/8 (0%, 0-32) | 0/8 (0%, 0-32) |
| markdown / trivial / 1 | 22 | 6/22 (27%, 13-48) | 4/22 (18%, 7-39) | 2/22 (9%, 3-28) |
| markdown / trivial / 2-3 | 5 | 0/5 (0%, 0-43) | 0/5 (0%, 0-43) | 0/5 (0%, 0-43) |
| markdown / trivial / 4+ | 5 | 0/5 (0%, 0-43) | 0/5 (0%, 0-43) | 0/5 (0%, 0-43) |
| nix / semantic / 1 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| nix / semantic / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| nix / trivial / 1 | 1 | 1/1 (100%, 21-100) | 1/1 (100%, 21-100) | 0/1 (0%, 0-79) |
| other / semantic / 1 | 13 | 0/13 (0%, 0-23) | 0/13 (0%, 0-23) | 0/13 (0%, 0-23) |
| other / semantic / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| other / semantic / 4+ | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| other / trivial / 1 | 21 | 5/21 (24%, 11-45) | 4/21 (19%, 8-40) | 1/21 (5%, 1-23) |
| other / trivial / 2-3 | 8 | 0/8 (0%, 0-32) | 0/8 (0%, 0-32) | 0/8 (0%, 0-32) |
| other / trivial / 4+ | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| python / semantic / 1 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| python / semantic / 2-3 | 2 | 0/2 (0%, 0-66) | 0/2 (0%, 0-66) | 0/2 (0%, 0-66) |
| python / semantic / 4+ | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| python / trivial / 1 | 5 | 2/5 (40%, 12-77) | 2/5 (40%, 12-77) | 0/5 (0%, 0-43) |
| python / trivial / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| rust / semantic / 1 | 44 | 2/44 (5%, 1-15) | 1/44 (2%, 0-12) | 1/44 (2%, 0-12) |
| rust / semantic / 2-3 | 30 | 0/30 (0%, 0-11) | 0/30 (0%, 0-11) | 0/30 (0%, 0-11) |
| rust / semantic / 4+ | 15 | 0/15 (0%, 0-20) | 0/15 (0%, 0-20) | 0/15 (0%, 0-20) |
| rust / trivial / 1 | 72 | 19/72 (26%, 18-38) | 19/72 (26%, 18-38) | 0/72 (0%, 0-5) |
| rust / trivial / 2-3 | 23 | 0/23 (0%, 0-14) | 0/23 (0%, 0-14) | 0/23 (0%, 0-14) |
| rust / trivial / 4+ | 8 | 0/8 (0%, 0-32) | 0/8 (0%, 0-32) | 0/8 (0%, 0-32) |
| shell / trivial / 1 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| toml / semantic / 1 | 20 | 0/20 (0%, 0-16) | 0/20 (0%, 0-16) | 0/20 (0%, 0-16) |
| toml / semantic / 2-3 | 4 | 0/4 (0%, 0-49) | 0/4 (0%, 0-49) | 0/4 (0%, 0-49) |
| toml / semantic / 4+ | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| toml / trivial / 1 | 13 | 3/13 (23%, 8-50) | 3/13 (23%, 8-50) | 0/13 (0%, 0-23) |
| toml / trivial / 2-3 | 2 | 0/2 (0%, 0-66) | 0/2 (0%, 0-66) | 0/2 (0%, 0-66) |
| typescript / semantic / 1 | 7 | 0/7 (0%, 0-35) | 0/7 (0%, 0-35) | 0/7 (0%, 0-35) |
| typescript / semantic / 2-3 | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| typescript / semantic / 4+ | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| typescript / trivial / 1 | 4 | 4/4 (100%, 51-100) | 4/4 (100%, 51-100) | 0/4 (0%, 0-49) |
| typescript / trivial / 4+ | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |
| yaml / semantic / 1 | 4 | 0/4 (0%, 0-49) | 0/4 (0%, 0-49) | 0/4 (0%, 0-49) |
| yaml / semantic / 2-3 | 6 | 0/6 (0%, 0-39) | 0/6 (0%, 0-39) | 0/6 (0%, 0-39) |
| yaml / semantic / 4+ | 2 | 0/2 (0%, 0-66) | 0/2 (0%, 0-66) | 0/2 (0%, 0-66) |
| yaml / trivial / 1 | 10 | 1/10 (10%, 2-40) | 1/10 (10%, 2-40) | 0/10 (0%, 0-28) |
| yaml / trivial / 2-3 | 17 | 0/17 (0%, 0-18) | 0/17 (0%, 0-18) | 0/17 (0%, 0-18) |
| yaml / trivial / 4+ | 1 | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) | 0/1 (0%, 0-79) |

Hunks claimed 194: exact 133, normalised 11, reordered 34, differs 16, unaligned 0.
Verifier levels (not_run is never a pass): L1: pass 50, fail 0, not_run 407, pass but wrong 4; L2: pass 38, fail 1, not_run 418, pass but wrong 3; L3: pass 48, fail 2, not_run 407, pass but wrong 4.

Gate: false_success_overall PASS (4/457); false_success_semantic FAIL (1/204); trivial_resolved FAIL (44/253); median_wall PASS (0.0)

## Strategy `oracle`

Headline (excluding needs_outside_edits): 457 cases, resolved 444/457 (97%, 95-98), solved (matches gold) 444/457 (97%, 95-98) of which byte-exact 444, false success 0/457 (0%, 0-1). needs_outside_edits: 209 cases, claimed resolved 203, not in any rate.

| class | cases | resolved | solved | false success |
| --- | --- | --- | --- | --- |
| semantic | 204 | 194/204 (95%, 91-97) | 194/204 (95%, 91-97) | 0/204 (0%, 0-2) |
| trivial | 253 | 250/253 (99%, 97-100) | 250/253 (99%, 97-100) | 0/253 (0%, 0-1) |

| language | cases | resolved | solved | false success |
| --- | --- | --- | --- | --- |
| c | 6 | 6/6 (100%, 61-100) | 6/6 (100%, 61-100) | 0/6 (0%, 0-39) |
| cpp | 15 | 15/15 (100%, 80-100) | 15/15 (100%, 80-100) | 0/15 (0%, 0-20) |
| html | 7 | 7/7 (100%, 65-100) | 7/7 (100%, 65-100) | 0/7 (0%, 0-35) |
| javascript | 19 | 17/19 (89%, 69-97) | 17/19 (89%, 69-97) | 0/19 (0%, 0-17) |
| json | 3 | 3/3 (100%, 44-100) | 3/3 (100%, 44-100) | 0/3 (0%, 0-56) |
| markdown | 62 | 60/62 (97%, 89-99) | 60/62 (97%, 89-99) | 0/62 (0%, 0-6) |
| nix | 3 | 3/3 (100%, 44-100) | 3/3 (100%, 44-100) | 0/3 (0%, 0-56) |
| other | 45 | 45/45 (100%, 92-100) | 45/45 (100%, 92-100) | 0/45 (0%, 0-8) |
| python | 10 | 10/10 (100%, 72-100) | 10/10 (100%, 72-100) | 0/10 (0%, 0-28) |
| rust | 192 | 188/192 (98%, 95-99) | 188/192 (98%, 95-99) | 0/192 (0%, 0-2) |
| shell | 1 | 1/1 (100%, 21-100) | 1/1 (100%, 21-100) | 0/1 (0%, 0-79) |
| toml | 40 | 36/40 (90%, 77-96) | 36/40 (90%, 77-96) | 0/40 (0%, 0-9) |
| typescript | 14 | 13/14 (93%, 69-99) | 13/14 (93%, 69-99) | 0/14 (0%, 0-22) |
| yaml | 40 | 40/40 (100%, 91-100) | 40/40 (100%, 91-100) | 0/40 (0%, 0-9) |

Hunks claimed 1499: exact 1462, normalised 0, reordered 0, differs 0, unaligned 37.
Verifier levels (not_run is never a pass): L1: pass 457, fail 0, not_run 0, pass but wrong 0; L2: pass 348, fail 13, not_run 96, pass but wrong 0; L3: pass 322, fail 135, not_run 0, pass but wrong 0.

Gold at L2 (parse): including cases labelled gold-parse-invalid: pass 521, fail 19, not_run 126; excluding the 1 labelled: pass 521, fail 18, not_run 126.

Gate: false_success_overall PASS (0/457); false_success_semantic PASS (0/204); trivial_resolved PASS (250/253); median_wall PASS (0.254)

