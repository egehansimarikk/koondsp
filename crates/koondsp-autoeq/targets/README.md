# Bundled target curves

These files are unmodified copies of published data. Values are absolute or relative dB; only the
shape matters, because Kōon DSP aligns every curve before using it.

| File | Curve | Source | License of the source |
| --- | --- | --- | --- |
| `harman-ie-2019.csv` | Harman in-ear 2019 | [AutoEq `targets/Harman in-ear 2019.csv`](https://github.com/jaakkopasanen/AutoEq/tree/master/targets) | MIT, © 2018-2022 Jaakko Pasanen |
| `harman-oe-2018.csv` | Harman over-ear 2018 | [AutoEq `targets/Harman over-ear 2018.csv`](https://github.com/jaakkopasanen/AutoEq/tree/master/targets) | MIT, © 2018-2022 Jaakko Pasanen |
| `diffuse-field-iso-11904-1.csv` | Diffuse field, ISO 11904-1 | [AutoEq `targets/Diffuse field ISO 11904-1.csv`](https://github.com/jaakkopasanen/AutoEq/tree/master/targets) | MIT, © 2018-2022 Jaakko Pasanen |
| `ief-neutral-2023.txt` | IEF Neutral 2023 (711 coupler), by Crinacle | [modernGraphTool `IEF Neutral 2023 Target.txt`](https://github.com/potatosalad775/modernGraphTool/tree/main/defaults/data/target) | MIT |

The license texts are in [`LICENSE-AutoEq`](LICENSE-AutoEq) and
[`LICENSE-modernGraphTool`](LICENSE-modernGraphTool).

A target only makes sense with measurements from a comparable rig. The in-ear curves here are meant
for IEC 60318-4 ("711") couplers, not for B&K 5128 measurements.
