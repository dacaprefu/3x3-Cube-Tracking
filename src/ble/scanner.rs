use crate::ble::clock_sync::{AlignedTimestamp, ClockSync};
use crate::ble::crypto::{extract_mac_from_properties, GanCipher};
use crate::ble::error::BleError;
use crate::ble::protocol::{decode_packet, GanEvent};
use btleplug::api::{Central, Characteristic, Manager as _, Peripheral as _, ScanFilter, WriteType};
use btleplug::platform::{Adapter, Manager, Peripheral};
use futures::StreamExt;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use uuid::Uuid;

// UUIDs característicos del servicio de datos de cubos GAN Gen4 (GAN i4)
pub const GAN_GEN4_SERVICE_UUID: Uuid = Uuid::from_u128(0x00000010_0000_fff7_fff6_fff5fff4fff0);
pub const GAN_GEN4_WRITE_CHAR_UUID: Uuid = Uuid::from_u128(0x00000011_0000_fff7_fff6_fff5fff4fff0);
pub const GAN_GEN4_NOTIFY_CHAR_UUID: Uuid = Uuid::from_u128(0x00000012_0000_fff7_fff6_fff5fff4fff0);

// UUIDs de respaldo GAN Gen2
pub const GAN_DATA_SERVICE_UUID: Uuid = Uuid::from_u128(0x0000fff0_0000_1000_8000_00805f9b34fb);
pub const GAN_NOTIFY_CHAR_UUID: Uuid = Uuid::from_u128(0x0000fff2_0000_1000_8000_00805f9b34fb);
pub const GAN_NOTIFY_CHAR_ALT_FFF6_UUID: Uuid = Uuid::from_u128(0x0000fff6_0000_1000_8000_00805f9b34fb);
pub const GAN_NOTIFY_CHAR_ALT_FFF7_UUID: Uuid = Uuid::from_u128(0x0000fff7_0000_1000_8000_00805f9b34fb);
pub const GAN_WRITE_CHAR_UUID: Uuid = Uuid::from_u128(0x0000fff1_0000_1000_8000_00805f9b34fb);

#[derive(Debug, Clone)]
pub struct DiscoveredGanCube {
    pub name: String,
    pub mac: [u8; 6],
    pub peripheral: Peripheral,
    pub adapter: Adapter,
}

/// Escanea en busca de dispositivos GAN durante un tiempo determinado.
pub async fn scan_for_gan_cubes(timeout: Duration) -> Result<Vec<DiscoveredGanCube>, BleError> {
    let manager = Manager::new().await?;
    let adapters = manager.adapters().await?;
    let adapter = adapters.into_iter().next().ok_or(BleError::NoAdapterAvailable)?;

    adapter.start_scan(ScanFilter::default()).await?;
    tokio::time::sleep(timeout).await;

    let peripherals = adapter.peripherals().await?;
    let mut discovered = Vec::new();

    for p in peripherals {
        if let Ok(Some(props)) = p.properties().await {
            let Some(name) = props.local_name.clone().filter(|n| !n.trim().is_empty()) else {
                continue;
            };
            let is_gan = name.contains("GAN") || name.contains("GanCube");

            if is_gan {
                let mac = match extract_mac_from_properties(&props) {
                    Ok(m) => m,
                    Err(_) => {
                        let addr = p.address().into_inner();
                        if addr != [0u8; 6] {
                            addr
                        } else {
                            continue;
                        }
                    }
                };
                println!(
                    "Cubo GAN detectado: {} (MAC: {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X})",
                    name, mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
                );
                discovered.push(DiscoveredGanCube {
                    name,
                    mac,
                    peripheral: p,
                    adapter: adapter.clone(),
                });
            }
        }
    }

    let _ = adapter.stop_scan().await;
    Ok(discovered)
}

#[derive(Clone)]
pub struct GanBleClient {
    peripheral: Peripheral,
    cipher: GanCipher,
    clock_sync: ClockSync,
    gen4_write_char: Option<Characteristic>,
}

impl GanBleClient {
    pub async fn connect(cube: DiscoveredGanCube) -> Result<Self, BleError> {
        println!("1/4: Deteniendo escaneo e iniciando connect()...");
        let _ = cube.adapter.stop_scan().await;
        tokio::time::sleep(Duration::from_millis(250)).await;

        let p = cube.peripheral;
        let is_connected = match p.is_connected().await {
            Ok(v) => v,
            Err(e) => {
                let msg = format!("Paso 1: connect() (is_connected) falló: {e}");
                println!("{msg}");
                let _ = p.disconnect().await;
                return Err(BleError::ConnectionFailed(msg));
            }
        };

        if !is_connected {
            match tokio::time::timeout(Duration::from_secs(6), p.connect()).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    let msg = format!("Paso 1: connect() falló: {e}");
                    println!("{msg}");
                    let _ = p.disconnect().await;
                    return Err(BleError::ConnectionFailed(msg));
                }
                Err(_) => {
                    let msg = "Paso 1: connect() falló: Timeout al conectar con el cubo (gira una cara para mantenerlo despierto e intenta de nuevo)".to_string();
                    println!("{msg}");
                    let _ = p.disconnect().await;
                    return Err(BleError::ConnectionFailed(msg));
                }
            }
        }

        println!("2/4: Conectado. Descubriendo servicios GATT...");
        match tokio::time::timeout(Duration::from_secs(6), p.discover_services()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let msg = format!("Paso 2: discover_services() falló: {e}");
                println!("{msg}");
                let _ = p.disconnect().await;
                return Err(BleError::ServiceDiscoveryFailed(msg));
            }
            Err(_) => {
                let msg = "Paso 2: discover_services() falló: Timeout descubriendo servicios GATT (gira una cara e intenta de nuevo)".to_string();
                println!("{msg}");
                let _ = p.disconnect().await;
                return Err(BleError::ServiceDiscoveryFailed(msg));
            }
        }

        let cipher = GanCipher::new(cube.mac);
        let clock_sync = ClockSync::new();
        let gen4_write_char = p
            .characteristics()
            .into_iter()
            .find(|c| c.uuid == GAN_GEN4_WRITE_CHAR_UUID);

        Ok(Self {
            peripheral: p,
            cipher,
            clock_sync,
            gen4_write_char,
        })
    }

    pub async fn disconnect(&self) {
        let _ = self.peripheral.disconnect().await;
    }

    /// Envía el comando GAN Gen4 para reiniciar/sincronizar el estado del cubo a resuelto.
    pub async fn send_gen4_reset_solved(&self) -> Result<(), BleError> {
        let Some(write_char) = self.gen4_write_char.as_ref() else {
            return Ok(());
        };
        // Comando Gen4 de reset de estado resuelto (opcode 0x05)
        let mut cmd = [0u8; 20];
        cmd[0] = 0xDD;
        cmd[1] = 0x05;
        cmd[3] = 0xED;
        let encrypted = self.cipher.encrypt_gan_packet(&cmd)?;
        self.peripheral
            .write(write_char, &encrypted, WriteType::WithoutResponse)
            .await
            .map_err(|e| BleError::Btleplug(format!("Error enviando reset Gen4: {e}")))
    }

    /// Inicia el bucle de recepción de eventos BLE en una tarea Tokio independiente
    /// desacoplada de la lógica de procesamiento.
    pub async fn start_event_stream(
        &self,
        event_sender: mpsc::Sender<(GanEvent, AlignedTimestamp)>,
    ) -> Result<(), BleError> {
        let chars = self.peripheral.characteristics();
        let notify_char = match chars
            .iter()
            .find(|c| c.uuid == GAN_GEN4_NOTIFY_CHAR_UUID)
            .or_else(|| {
                chars.iter().find(|c| {
                    c.uuid == GAN_NOTIFY_CHAR_UUID
                        || c.uuid == GAN_NOTIFY_CHAR_ALT_FFF6_UUID
                        || c.uuid == GAN_NOTIFY_CHAR_ALT_FFF7_UUID
                })
            })
            .cloned()
        {
            Some(c) => c,
            None => {
                let found_uuids: Vec<String> = chars
                    .iter()
                    .map(|c| format!("{} (svc: {})", c.uuid, c.service_uuid))
                    .collect();
                let msg = format!(
                    "Paso 3: encontrar característica 00000012-0000-fff7-fff6-fff5fff4fff0 falló. Características encontradas ({}): [{}]",
                    found_uuids.len(),
                    found_uuids.join(", ")
                );
                println!("{msg}");
                let _ = self.peripheral.disconnect().await;
                return Err(BleError::ServiceDiscoveryFailed(msg));
            }
        };

        let is_gen4 = notify_char.uuid == GAN_GEN4_NOTIFY_CHAR_UUID;
        let gen4_write_char = chars
            .iter()
            .find(|c| c.uuid == GAN_GEN4_WRITE_CHAR_UUID)
            .cloned();

        println!("3/4: Servicios descubiertos. Suscribiendo a notificaciones...");
        if let Err(e) = self.peripheral.subscribe(&notify_char).await {
            let msg = format!("Paso 4: subscribe() falló: {e}");
            println!("{msg}");
            let _ = self.peripheral.disconnect().await;
            return Err(BleError::Btleplug(msg));
        }

        let mut notifications = match self.peripheral.notifications().await {
            Ok(n) => n,
            Err(e) => {
                let msg = format!("Paso 4: subscribe() (notifications) falló: {e}");
                println!("{msg}");
                let _ = self.peripheral.disconnect().await;
                return Err(BleError::Btleplug(msg));
            }
        };

        // En GAN Gen4, enviamos paquetes iniciales de solicitud de estado y activación (opcode 0x01, 0x04 y 0x05)
        // por la característica de escritura 00000011-... para que el cubo reporte su estado y active stream.
        if is_gen4 {
            if let Some(write_char) = gen4_write_char {
                for opcode in [0x01u8, 0x04u8, 0x05u8] {
                    let mut cmd = [0u8; 20];
                    cmd[0] = 0xDD;
                    cmd[1] = opcode;
                    cmd[3] = 0xED;
                    if let Ok(encrypted_cmd) = self.cipher.encrypt_gan_packet(&cmd) {
                        if self
                            .peripheral
                            .write(&write_char, &encrypted_cmd, WriteType::WithoutResponse)
                            .await
                            .is_err()
                        {
                            let _ = self
                                .peripheral
                                .write(&write_char, &encrypted_cmd, WriteType::WithResponse)
                                .await;
                        }
                    }
                }
            }
        }

        let cipher = self.cipher.clone();
        let mut clock_sync = self.clock_sync.clone();

        tokio::spawn(async move {
            let mut decoded_log_count: usize = 0;
            let mut last_move_serial: Option<u16> = None;
            while let Some(data) = notifications.next().await {
                if data.value.len() < 16 {
                    continue;
                }
                if decoded_log_count < 15 {
                    println!(
                        "Paquete BLE recibido ({} bytes): {:02X?}",
                        data.value.len(),
                        &data.value
                    );
                }
                let receipt_instant = Instant::now();
                // Desencriptar paquete GAN de 20 bytes en dos bloques solapados de 16 bytes
                match cipher.decrypt_gan_packet(&data.value) {
                    Ok(decrypted) => {
                        if decoded_log_count < 15 {
                            println!("Gen4 decodificado (20B): {:02X?}", &decrypted);
                            decoded_log_count += 1;
                        }
                        if matches!(decrypted.first().copied(), Some(0xED | 0xEF)) {
                            continue;
                        }
                        if let Ok(event) = decode_packet(&decrypted) {
                            if let GanEvent::Move(ref m_ev) = event {
                                if let Some(last_seq) = last_move_serial {
                                    if m_ev.sequence_number == last_seq {
                                        continue; // Deduplicación estricta por serial
                                    }
                                }
                                last_move_serial = Some(m_ev.sequence_number);
                            }
                            let aligned =
                                clock_sync.synchronize(event.hardware_timestamp_ms(), receipt_instant);
                            if event_sender.send((event, aligned)).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        if decoded_log_count < 15 {
                            println!("Error desencriptando paquete Gen4: {e}");
                            decoded_log_count += 1;
                        }
                    }
                }
            }
        });

        println!("4/4: Stream BLE activo y escuchando giros.");
        Ok(())
    }
}
