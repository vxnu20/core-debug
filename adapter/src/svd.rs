//! SVD (CMSIS System View Description) support.
//!
//! Loads a vendor `.svd` file into a flat model of peripherals, registers and
//! bit fields, which the session shows as a "Peripherals" scope.

use std::path::Path;
use svd_parser::svd::{self, Access, Endian, RegisterCluster};

#[derive(Debug)]
pub struct Device {
    pub peripherals: Vec<Peripheral>,
    pub big_endian: bool,
}

#[derive(Debug)]
pub struct Peripheral {
    pub name: String,
    pub base: u64,
    pub registers: Vec<Register>,
}

#[derive(Debug)]
pub struct Register {
    /// Includes the cluster prefix, e.g. `CH0_CR`.
    pub name: String,
    pub address: u64,
    /// Size in bits.
    pub size: u32,
    pub readable: bool,
    /// Reading changes hardware state (e.g. clears a flag), so it is never read
    /// implicitly.
    pub read_side_effects: bool,
    pub fields: Vec<Field>,
}

#[derive(Debug)]
pub struct Field {
    pub name: String,
    pub lsb: u32,
    pub width: u32,
    pub readable: bool,
    /// Enumerated values: (value, name).
    pub values: Vec<(u64, String)>,
}

impl Register {
    pub fn bytes(&self) -> u32 {
        self.size.div_ceil(8).max(1)
    }

    pub fn format_value(&self, value: u64) -> String {
        let digits = self.size.div_ceil(4).max(1) as usize;
        format!("0x{value:0digits$X}")
    }
}

impl Field {
    pub fn label(&self) -> String {
        if self.width == 1 {
            format!("{} [{}]", self.name, self.lsb)
        } else {
            format!("{} [{}:{}]", self.name, self.lsb + self.width - 1, self.lsb)
        }
    }

    pub fn extract(&self, register_value: u64) -> u64 {
        let mask = if self.width >= 64 { u64::MAX } else { (1u64 << self.width) - 1 };
        (register_value >> self.lsb) & mask
    }

    pub fn format_value(&self, register_value: u64) -> String {
        let v = self.extract(register_value);
        let number = if self.width == 1 { v.to_string() } else { format!("0x{v:X}") };
        match self.values.iter().find(|(value, _)| *value == v) {
            Some((_, name)) => format!("{number} ({name})"),
            None => number,
        }
    }
}

pub fn load(path: &Path) -> Result<Device, String> {
    let xml = std::fs::read_to_string(path)
        .map_err(|e| format!("Could not read SVD file {}: {e}", path.display()))?;
    parse(&xml).map_err(|e| format!("Could not parse SVD file {}: {e}", path.display()))
}

pub fn parse(xml: &str) -> Result<Device, String> {
    let config = svd_parser::Config::default()
        .expand(true)
        .expand_properties(true)
        .validate_level(svd::ValidateLevel::Disabled);
    let device = svd_parser::parse_with_config(xml, &config).map_err(|e| format!("{e:#}"))?;

    let mut peripherals: Vec<Peripheral> = device
        .peripherals
        .iter()
        .map(|p| {
            let mut registers = Vec::new();
            if let Some(children) = &p.registers {
                collect(children, p.base_address, "", &mut registers);
            }
            registers.sort_by_key(|r| r.address);
            Peripheral {
                name: p.name.clone(),
                base: p.base_address,
                registers,
            }
        })
        .collect();
    peripherals.sort_by(|a, b| a.name.cmp(&b.name));

    Ok(Device {
        peripherals,
        big_endian: device.cpu.as_ref().is_some_and(|c| c.endian == Endian::Big),
    })
}

fn collect(children: &[RegisterCluster], base: u64, prefix: &str, out: &mut Vec<Register>) {
    for child in children {
        match child {
            RegisterCluster::Register(r) => {
                let access = r.properties.access.unwrap_or(Access::ReadWrite);
                let fields: Vec<Field> = r
                    .fields()
                    .map(|f| Field {
                        name: f.name.clone(),
                        lsb: f.bit_range.lsb(),
                        width: f.bit_range.width,
                        readable: f.access.unwrap_or(access).can_read(),
                        values: f
                            .enumerated_values
                            .iter()
                            .flat_map(|ev| ev.values.iter())
                            .filter_map(|v| Some((v.value?, v.name.clone())))
                            .collect(),
                    })
                    .collect();
                let field_side_effects = r.fields().any(|f| f.read_action.is_some());
                out.push(Register {
                    name: format!("{prefix}{}", r.name),
                    address: base + u64::from(r.address_offset),
                    size: r.properties.size.unwrap_or(32),
                    readable: access.can_read(),
                    read_side_effects: r.read_action.is_some() || field_side_effects,
                    fields,
                });
            }
            RegisterCluster::Cluster(c) => collect(
                &c.children,
                base + u64::from(c.address_offset),
                &format!("{prefix}{}.", c.name),
                out,
            ),
        }
    }
}

/// Assemble a register value from bytes read from target memory.
pub fn value_from_bytes(bytes: &[u8], big_endian: bool) -> u64 {
    let fold = |acc: u64, b: &u8| (acc << 8) | u64::from(*b);
    if big_endian {
        bytes.iter().fold(0, fold)
    } else {
        bytes.iter().rev().fold(0, fold)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SVD: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<device schemaVersion="1.3">
  <name>TEST</name>
  <addressUnitBits>8</addressUnitBits>
  <width>32</width>
  <size>32</size>
  <access>read-write</access>
  <peripherals>
    <peripheral>
      <name>GPIOA</name>
      <baseAddress>0x40020000</baseAddress>
      <registers>
        <register>
          <name>MODER</name>
          <addressOffset>0x0</addressOffset>
          <fields>
            <field>
              <name>MODER0</name>
              <bitOffset>0</bitOffset>
              <bitWidth>2</bitWidth>
              <enumeratedValues>
                <enumeratedValue><name>Input</name><value>0</value></enumeratedValue>
                <enumeratedValue><name>Output</name><value>1</value></enumeratedValue>
              </enumeratedValues>
            </field>
            <field><name>MODER1</name><bitRange>[3:2]</bitRange></field>
          </fields>
        </register>
        <register>
          <name>BSRR</name>
          <addressOffset>0x18</addressOffset>
          <access>write-only</access>
        </register>
        <register>
          <dim>2</dim>
          <dimIncrement>4</dimIncrement>
          <name>AFR%s</name>
          <addressOffset>0x20</addressOffset>
        </register>
      </registers>
    </peripheral>
    <peripheral derivedFrom="GPIOA">
      <name>GPIOB</name>
      <baseAddress>0x40020400</baseAddress>
    </peripheral>
    <peripheral>
      <name>USART1</name>
      <baseAddress>0x40011000</baseAddress>
      <registers>
        <register>
          <name>DR</name>
          <addressOffset>0x4</addressOffset>
          <size>16</size>
          <readAction>clear</readAction>
        </register>
        <cluster>
          <name>CH0</name>
          <addressOffset>0x100</addressOffset>
          <register><name>CR</name><addressOffset>0x8</addressOffset></register>
        </cluster>
      </registers>
    </peripheral>
  </peripherals>
</device>"#;

    #[test]
    fn parses_peripherals_registers_and_fields() {
        let dev = parse(SVD).unwrap();
        let names: Vec<_> = dev.peripherals.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["GPIOA", "GPIOB", "USART1"]);

        let gpioa = &dev.peripherals[0];
        let regs: Vec<_> = gpioa.registers.iter().map(|r| (r.name.as_str(), r.address)).collect();
        assert_eq!(
            regs,
            [
                ("MODER", 0x4002_0000),
                ("BSRR", 0x4002_0018),
                ("AFR0", 0x4002_0020),
                ("AFR1", 0x4002_0024)
            ]
        );
        assert!(!gpioa.registers[1].readable, "BSRR is write-only");

        let moder = &gpioa.registers[0];
        assert_eq!(moder.fields[0].label(), "MODER0 [1:0]");
        assert_eq!(moder.fields[0].format_value(0b0101), "0x1 (Output)");
        assert_eq!(moder.fields[1].format_value(0b0101), "0x1");

        // derivedFrom copies the registers to the new base address.
        let gpiob = &dev.peripherals[1];
        assert_eq!(gpiob.registers[0].address, 0x4002_0400);

        let usart = &dev.peripherals[2];
        assert!(usart.registers[0].read_side_effects, "DR clears on read");
        assert_eq!(usart.registers[0].format_value(0x2a), "0x002A");
        assert_eq!(usart.registers[1].name, "CH0_CR", "expand() flattens clusters");
        assert_eq!(usart.registers[1].address, 0x4001_1108);
    }

    /// Parse a real vendor SVD: `SVD_FILE=path/to/chip.svd cargo test -p core-debug-adapter -- --ignored`
    #[test]
    #[ignore]
    fn parses_real_svd_file() {
        let path = std::env::var("SVD_FILE").expect("set SVD_FILE");
        let start = std::time::Instant::now();
        let dev = load(Path::new(&path)).unwrap();
        let registers: usize = dev.peripherals.iter().map(|p| p.registers.len()).sum();
        let fields: usize = dev
            .peripherals
            .iter()
            .flat_map(|p| &p.registers)
            .map(|r| r.fields.len())
            .sum();
        println!(
            "{path}: {} peripherals, {registers} registers, {fields} fields in {:?}",
            dev.peripherals.len(),
            start.elapsed()
        );
        assert!(!dev.peripherals.is_empty() && registers > 0);
    }

    #[test]
    fn assembles_values() {
        assert_eq!(value_from_bytes(&[0x78, 0x56, 0x34, 0x12], false), 0x1234_5678);
        assert_eq!(value_from_bytes(&[0x12, 0x34], true), 0x1234);
    }
}
