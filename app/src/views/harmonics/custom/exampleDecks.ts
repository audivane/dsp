import classA1969Bjt from "../../../../../crates/protocol/catalog/circuits/class-a-1969-bjt.txt?raw";
import classAbLinAmp from "../../../../../crates/protocol/catalog/circuits/class-ab-lin-amp.txt?raw";
import complementaryFet from "../../../../../crates/protocol/catalog/circuits/complementary-fet.txt?raw";
import complementaryHeadphone from "../../../../../crates/protocol/catalog/circuits/complementary-headphone.txt?raw";
import jfetLine from "../../../../../crates/protocol/catalog/circuits/jfet-line.txt?raw";
import seMosfetAmp from "../../../../../crates/protocol/catalog/circuits/se-mosfet-amp.txt?raw";
import seMosfetPreamp from "../../../../../crates/protocol/catalog/circuits/se-mosfet-preamp.txt?raw";
import setPowerAmp from "../../../../../crates/protocol/catalog/circuits/set-power-amp.txt?raw";
import srppTubePreamp from "../../../../../crates/protocol/catalog/circuits/srpp-tube-preamp.txt?raw";
import symmetricalClassAbAmp from "../../../../../crates/protocol/catalog/circuits/symmetrical-class-ab-amp.txt?raw";
import { EXAMPLE_DECK } from "../../../lib/harmonics/customCircuit";

export type ExampleDeck = {
  id: string;
  name: string;
  file: string;
  level: "line" | "speaker";
  ports: number;
  text: string;
  /** Larger than the 8-port live limit: runs Quick fit unless Expert mode is active. */
  needsExpertOrFit?: boolean;
  /** Too large for live playback: runs Quick fit by default. */
  quickFit?: boolean;
};

export const EXAMPLE_DECKS: readonly ExampleDeck[] = [
  { id: "jfet", name: "J113 line stage", file: "jfet-line.txt", level: "line", ports: 2, text: jfetLine },
  {
    id: "se-mosfet-preamp",
    name: "Single-ended Class A MOSFET preamp",
    file: "se-mosfet-preamp.txt",
    level: "line",
    ports: 2,
    text: seMosfetPreamp,
  },
  {
    id: "srpp-tube",
    name: "SRPP tube line preamp",
    file: "srpp-tube-preamp.txt",
    level: "line",
    ports: 4,
    text: srppTubePreamp,
  },
  { id: "otl", name: "OTL headphone amp", file: "otl.cir", level: "speaker", ports: 4, text: EXAMPLE_DECK },
  {
    id: "se-mosfet-amp",
    name: "Single-ended Class A MOSFET power amp",
    file: "se-mosfet-amp.txt",
    level: "speaker",
    ports: 6,
    text: seMosfetAmp,
  },
  {
    id: "set-amp",
    name: "Single-ended triode power amp",
    file: "set-power-amp.txt",
    level: "speaker",
    ports: 6,
    text: setPowerAmp,
  },
  {
    id: "class-a-1969",
    name: "1969 Class A BJT power amp",
    file: "class-a-1969-bjt.txt",
    level: "speaker",
    ports: 8,
    text: classA1969Bjt,
  },
  {
    id: "fet",
    name: "Complementary Class A FET amp",
    file: "complementary-fet.txt",
    level: "speaker",
    ports: 12,
    text: complementaryFet,
    needsExpertOrFit: true,
  },
  {
    id: "class-ab-lin",
    name: "Class AB Lin-topology power amp",
    file: "class-ab-lin-amp.txt",
    level: "speaker",
    ports: 16,
    text: classAbLinAmp,
    needsExpertOrFit: true,
  },
  {
    id: "symmetrical-class-ab",
    name: "Symmetrical Class AB power amp",
    file: "symmetrical-class-ab-amp.txt",
    level: "speaker",
    ports: 26,
    text: symmetricalClassAbAmp,
    quickFit: true,
  },
  {
    id: "headphone",
    name: "Complementary JFET-BJT headphone amp",
    file: "complementary-headphone.txt",
    level: "speaker",
    ports: 28,
    text: complementaryHeadphone,
    quickFit: true,
  },
];
