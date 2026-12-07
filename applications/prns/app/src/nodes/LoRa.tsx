import { Button, Text, TextInput } from "../ui/primitives";
import { useMemo, useState } from "react";
import { View } from "react-native";
import { prns_host_uniffi as rc } from "@prns/app-bindings";
import { useStyles } from "../ui";
import { detail, label } from "./presentation";

/** UI checks only lossless integer transport. Rust owns radio/regional rules. */
export function integer(text: string, minimum: number, maximum: number): number | undefined {
  if (!/^-?\d+$/.test(text.trim())) return undefined;
  const value = Number(text);
  return Number.isSafeInteger(value) && value >= minimum && value <= maximum ? value : undefined;
}
const radioLabel = (value: string) => /^Bw\d+kHz$/.test(value) ? value.slice(2, -3) + " kHz" : /^Cr4\d$/.test(value) ? "4/" + value.slice(-1) : label(value);

function Choices<T extends number>({ title, values, selected, choose, disabled }: {
  title: string; values: Record<string, string | number>; selected: T | undefined; choose(value: T): void; disabled: boolean;
}) {
  const styles = useStyles();
  return <View><Text>{title}</Text><View style={styles.row}>{Object.entries(values).filter(([, value]) => typeof value === "number").map(([name, value]) => <Button key={name} title={radioLabel(name)} accessibilityLabel={`${title}: ${radioLabel(name)}`} accessibilityState={{ selected: selected === value }} disabled={disabled} onPress={() => choose(value as T)} />)}</View></View>;
}

export function LoRa({ id, reported, supported, disabled, review }: {
  id: rc.RemoteControlInterfaceId; reported: rc.RemoteControlLoRaProfile | undefined;
  supported: rc.RemoteControlRequestSet; disabled: boolean; review(request: rc.RemoteControlRequest): void;
}) {
  const styles = useStyles();
  const [region, setRegion] = useState<rc.RemoteControlSubGRegion>();
  const [frequency, setFrequency] = useState("");
  const [power, setPower] = useState("");
  const [preamble, setPreamble] = useState("");
  const [spreadingFactor, setSpreadingFactor] = useState<rc.RemoteControlSpreadingFactor>();
  const [bandwidth, setBandwidth] = useState<rc.RemoteControlLoraBandwidth>();
  const [codingRate, setCodingRate] = useState<rc.RemoteControlCodingRate>();
  const [error, setError] = useState<string>();
  const decodedReported = useMemo(() => decodeLoRaProfile(reported), [reported?.value]);
  const hz = integer(frequency, 0, 0xffff_ffff);
  const dbm = integer(power, -128, 127);
  const symbols = integer(preamble, 0, 0xffff);
  const complete = hz !== undefined && dbm !== undefined && symbols !== undefined && spreadingFactor !== undefined && bandwidth !== undefined && codingRate !== undefined && region !== undefined;
  function load() {
    if (decodedReported === undefined) return;
    const value = decodedReported;
    setFrequency(value.frequency.value.toString()); setPower(value.txPower.value.toString()); setPreamble(value.preamble.value.toString());
    setSpreadingFactor(value.modulation.inner.spreadingFactor); setBandwidth(value.modulation.inner.bandwidth); setCodingRate(value.modulation.inner.codingRate);
    setRegion(value.region);
    setError(undefined);
  }
  function prepare() {
    if (disabled || !complete || hz === undefined || dbm === undefined || symbols === undefined || spreadingFactor === undefined || bandwidth === undefined || codingRate === undefined || region === undefined) return;
    try {
      const modulation = new rc.RemoteControlModulation.Lora({ spreadingFactor, bandwidth, codingRate });
      const built = rc.remoteControlRadioProfile(region, { value: hz }, modulation, { value: dbm }, { value: symbols });
      if (built.tag === rc.RemoteControlRadioProfileSettlement_Tags.Failed) throw built.inner.failure;
      const encoded = rc.remoteControlLoraProfileFromRadio(built.inner.value);
      if (encoded === undefined) throw new Error("This profile cannot be represented by the node's radio protocol.");
      setError(undefined);
      review(new rc.RemoteControlRequest.SetInterfaceLoRaProfile({ id, profile: encoded }));
    } catch (cause) { setError(detail(cause)); }
  }
  if (!supported.kinds.includes(rc.RemoteControlRequestKind.SetInterfaceLoRaProfile)) return null;
  return <View style={styles.card}>
    <Text style={styles.title}>LoRa settings</Text>
    <Text>Use compatible settings on the nodes you want to reach. The app checks the region's rules; the node separately checks its hardware. Changing these settings can disconnect this radio.</Text>
    {decodedReported !== undefined && <Button title="Copy reported radio profile into editor" disabled={disabled} onPress={load} />}
    <Choices title="Region" values={rc.RemoteControlRegulatoryRegion} selected={region?.tag === rc.RemoteControlSubGRegion_Tags.Regulated ? region.inner.value : undefined} choose={(value: rc.RemoteControlRegulatoryRegion) => setRegion(new rc.RemoteControlSubGRegion.Regulated({ value }))} disabled={disabled} />
    <Button title="Explicit custom region" accessibilityState={{ selected: region?.tag === rc.RemoteControlSubGRegion_Tags.Custom }} disabled={disabled} onPress={() => setRegion(new rc.RemoteControlSubGRegion.Custom())} />
    {region?.tag === rc.RemoteControlSubGRegion_Tags.Custom && <Text>Custom region uses the core's explicit custom-band policy. Choose settings appropriate for your deployment.</Text>}
    <TextInput accessibilityLabel="Radio frequency in Hz" placeholder="Frequency (Hz)" value={frequency} onChangeText={setFrequency} keyboardType="number-pad" style={styles.input} editable={!disabled} />
    <Choices title="Spreading factor" values={rc.RemoteControlSpreadingFactor} selected={spreadingFactor} choose={setSpreadingFactor} disabled={disabled} />
    <Choices title="Bandwidth" values={rc.RemoteControlLoraBandwidth} selected={bandwidth} choose={setBandwidth} disabled={disabled} />
    <Choices title="Coding rate" values={rc.RemoteControlCodingRate} selected={codingRate} choose={setCodingRate} disabled={disabled} />
    <TextInput accessibilityLabel="Transmit power in dBm" placeholder="Transmit power (dBm)" value={power} onChangeText={setPower} keyboardType="numbers-and-punctuation" style={styles.input} editable={!disabled} />
    <TextInput accessibilityLabel="Preamble symbols" placeholder="Preamble symbols" value={preamble} onChangeText={setPreamble} keyboardType="number-pad" style={styles.input} editable={!disabled} />
    {!complete && <Text>Choose the modulation and region, and enter whole numbers in each field.</Text>}
    <Button title="Validate and review LoRa profile" disabled={disabled || !complete} onPress={prepare} />
    {error !== undefined && <Text accessibilityRole="alert" style={styles.error}>{error}</Text>}
  </View>;
}

/** The Sub-GHz profile a node reported, if this app can decode it. */
export function decodeLoRaProfile(reported: rc.RemoteControlLoRaProfile | undefined): rc.RemoteControlRadioProfile | undefined {
  if (reported === undefined) return undefined;
  try { return rc.remoteControlLoraProfileRadio(reported); } catch { return undefined; }
}

export function LoRaFacts({ profile }: { profile: rc.RemoteControlRadioProfile | undefined }) {
  if (profile === undefined) return <Text>No supported radio profile.</Text>;
  const modulation = profile.modulation.inner;
  return <View>
    <Text>Region: {profile.region.tag === rc.RemoteControlSubGRegion_Tags.Custom ? "Custom" : label(rc.RemoteControlRegulatoryRegion[profile.region.inner.value] ?? "")}</Text>
    <Text>Frequency: {profile.frequency.value} Hz</Text>
    <Text>Spreading factor: {label(rc.RemoteControlSpreadingFactor[modulation.spreadingFactor] ?? "")}</Text>
    <Text>Bandwidth: {radioLabel(rc.RemoteControlLoraBandwidth[modulation.bandwidth] ?? "")}</Text>
    <Text>Coding rate: {radioLabel(rc.RemoteControlCodingRate[modulation.codingRate] ?? "")}</Text>
    <Text>Transmit power: {profile.txPower.value} dBm · preamble: {profile.preamble.value} symbols</Text>
  </View>;
}
