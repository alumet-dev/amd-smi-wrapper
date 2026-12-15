//! Handles used to manipulate the devices.

use std::{
    cell::RefCell,
    collections::{HashMap, hash_map::Entry},
    ffi::{c_char, c_void},
    fs::File,
    io::{self, Read, Seek},
    mem::MaybeUninit,
    path::Path,
    ptr::{self},
};

use crate::{
    AmdSmi,
    error::AmdError,
    metrics::{
        asic_info::AmdAsicInfo, clock_info::AmdClockInfo, power_info::AmdPowerInfo,
        process_info::AmdProcessInfo, *,
    },
    utils::c_buffer_to_string,
};

use amd_smi_wrapper_sys::versions::stable::{
    self, AMDSMI_STATUS_SUCCESS, amdsmi_processor_handle, amdsmi_socket_handle,
};

#[cfg(feature = "mock")]
use mockall::automock;

pub struct AmdSocketHandle {
    pub(crate) amdsmi: AmdSmi,
    pub(crate) inner: amdsmi_socket_handle,
}

/// Stores a KFD file, which is a virtual file provided by the driver containing
/// some metrics.
/// There is one such file per combination of device, process running on the device, and metric.
///
/// We use this method to retrieve some per process metrics which may not be correctly
/// reported by the API, in particular:
///     - vram
///     - occupancy
///     - evicted_time
#[derive(Debug)]
pub struct KfdFile {
    file: File,
}

impl KfdFile {
    pub fn new<P: AsRef<Path> + 'static>(path: P) -> io::Result<Self> {
        let file = File::open(path)?;
        Ok(Self { file })
    }

    /// Collects measurements from the underlying "file", using `io_buf` as an intermediary I/O buffer.
    pub(crate) fn measure(&mut self, io_buf: &mut Vec<u8>) -> io::Result<u64> {
        io_buf.clear();
        self.file.rewind()?;
        self.file.read_to_end(io_buf)?;
        unsafe { parse_single_u64(io_buf) }
    }

    /// Creates the path to the file containing the `vram` value.
    fn build_vram_path(root: &str, pid: u32, kfd_id: u64) -> String {
        format!("{root}/{pid}/vram_{kfd_id}")
    }

    /// Creates the path to the file containing the `occupancy` value.
    fn build_occupancy_path(root: &str, pid: u32, kfd_id: u64) -> String {
        format!("{root}/{pid}/stats_{kfd_id}/cu_occupancy")
    }

    /// Creates the path to the file containing the `evicted_ms` value.
    fn build_evicted_ms_path(root: &str, pid: u32, kfd_id: u64) -> String {
        format!("{root}/{pid}/stats_{kfd_id}/evicted_ms")
    }

    /// Creates the path to the file containing the `sdma` value.
    fn build_sdma_path(root: &str, pid: u32, kfd_id: u64) -> String {
        format!("{root}/{pid}/sdma_{kfd_id}")
    }
}

/// Parses a single `u64` value from `io_buf`.
///
/// # Safety
/// The bytes passed in must be valid UTF-8.
pub unsafe fn parse_single_u64(io_buf: &[u8]) -> io::Result<u64> {
    let content = unsafe { std::str::from_utf8_unchecked(io_buf.trim_ascii_end()) };
    let value: u64 = content
        .parse()
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
    Ok(value)
}

/// Stores some [KfdFile] corresponding to one device. The device corresponding
/// to this cache is identified by `kfd_id`.
/// These files contain per process metrics (such as occupancy, vram usage ...).
/// A file is opened once, then stored and read from `kfd_files`.
/// `root` is the root of the path to these files, which can be changed for test purposes.
pub struct KfdCache {
    root: String,
    kfd_files: RefCell<HashMap<String, KfdFile>>,
    pub(crate) kfd_id: Option<u64>,
}

impl KfdCache {
    pub fn new(kfd_id: Option<u64>) -> Self {
        Self {
            root: Self::build_sysfs_path(),
            kfd_files: RefCell::new(HashMap::new()),
            kfd_id,
        }
    }

    /// Mocks the root in the sysfs for tests.
    #[cfg(test)]
    pub fn new_in(root: &Path, kfd_id: u64) -> Self {
        Self {
            root: root.to_str().unwrap().to_string(),
            kfd_files: RefCell::default(),
            kfd_id: Some(kfd_id),
        }
    }

    /// Creates the root of the path in the sysfs where values can then be found and read.
    fn build_sysfs_path() -> String {
        "/sys/class/kfd/kfd/proc".to_string()
    }

    fn read_or_create(&self, path: String, io_buf: &mut Vec<u8>) -> Result<u64, std::io::Error> {
        let mut files = self.kfd_files.borrow_mut();
        let kfd_file = match files.entry(path) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => {
                let f = KfdFile::new(e.key().clone())?;
                e.insert(f)
            }
        };
        kfd_file.measure(io_buf)
    }

    /// Returns the current `occupancy` of the process `pid` on the GPU with id `kfd_id`.
    pub fn get_occupancy(
        &self,
        pid: u32,
        kfd_id: u64,
        io_buf: &mut Vec<u8>,
    ) -> Result<u64, std::io::Error> {
        let path = KfdFile::build_occupancy_path(&self.root, pid, kfd_id);
        self.read_or_create(path, io_buf)
    }

    /// Returns the current `vram` of the process `pid` on the GPU with id `kfd_id`.
    pub fn get_vram(
        &self,
        pid: u32,
        kfd_id: u64,
        io_buf: &mut Vec<u8>,
    ) -> Result<u64, std::io::Error> {
        let path = KfdFile::build_vram_path(&self.root, pid, kfd_id);
        self.read_or_create(path, io_buf)
    }

    /// Returns the current `evicted_time` of the process `pid` on the GPU with id `kfd_id`.
    pub fn get_evicted_ms(
        &self,
        pid: u32,
        kfd_id: u64,
        io_buf: &mut Vec<u8>,
    ) -> Result<u64, std::io::Error> {
        let path = KfdFile::build_evicted_ms_path(&self.root, pid, kfd_id);
        self.read_or_create(path, io_buf)
    }

    /// Returns the current `sdma` of the process `pid` on the GPU with id `kfd_id`.
    pub fn get_sdma(
        &self,
        pid: u32,
        kfd_id: u64,
        io_buf: &mut Vec<u8>,
    ) -> Result<u64, std::io::Error> {
        let path = KfdFile::build_sdma_path(&self.root, pid, kfd_id);
        self.read_or_create(path, io_buf)
    }
}

pub struct AmdProcessorHandle {
    pub(crate) amdsmi: AmdSmi,
    pub(crate) inner: amdsmi_processor_handle,
    pub(crate) kfd_cache: KfdCache,
}

/// Handle to a socket in the system.
#[cfg_attr(feature = "mock", automock(type ProcessorHandle=MockProcessorHandle;))]
pub trait SocketHandle {
    /// The type of processor handles returned by this socket.
    type ProcessorHandle: ProcessorHandle;

    /// # Safety
    /// The pointer `s` passed should be a valid pointer to an amdsmi_processor_handle struct
    unsafe fn create_handle(&self, s: *mut c_void) -> AmdProcessorHandle;

    /// Lists the processors associated to this socket.
    fn processor_handles(&self) -> Result<Vec<Self::ProcessorHandle>, AmdError>;
}

impl SocketHandle for AmdSocketHandle {
    type ProcessorHandle = AmdProcessorHandle;

    unsafe fn create_handle(&self, s: *mut c_void) -> AmdProcessorHandle {
        // Fetching the kfd id of this processor.
        // This will be useful later for retrieving per process metrics.
        let mut kfd = stable::amdsmi_kfd_info_t {
            kfd_id: 0,
            node_id: 0,
            current_partition_id: 0,
            reserved: [0; 12],
        };
        let status = unsafe {
            self.amdsmi
                .clone()
                .shared
                .inner
                .lib_stable
                .amdsmi_get_gpu_kfd_info(s, &mut kfd)
        };
        let kfd_id = match status {
            AMDSMI_STATUS_SUCCESS => {
                log::debug!("amdsmi_get_gpu_kfd_info success: got {kfd:?}");
                Some(kfd.kfd_id)
            }
            // only log the error, to keep running.
            err => {
                log::error!(
                    "Error fetching kfd_id. Some per process metrics will be missing: {}",
                    self.amdsmi.clone().build_error(err)
                );
                None
            }
        };

        // We have to create the handle temporarily to access its methods.
        AmdProcessorHandle {
            amdsmi: self.amdsmi.clone(),
            inner: s,
            kfd_cache: KfdCache::new(kfd_id),
        }
    }

    fn processor_handles(&self) -> Result<Vec<Self::ProcessorHandle>, AmdError> {
        let mut processor_count = 0;

        // Query the number of processor handles for the given socket.
        // SAFETY: According the AMD-SMI library documentation, passing `null_mut()` is safe which sets `processor_count` to the number of processors available for this socket.
        let result = unsafe {
            self.amdsmi
                .shared
                .inner
                .lib_stable
                .amdsmi_get_processor_handles(self.inner, &mut processor_count, ptr::null_mut())
        };
        self.amdsmi.check_status(result)?;

        // Allocate a vector of nulls.
        let mut processor_handles = vec![ptr::null_mut(); processor_count as usize];

        // Fill the buffer with processor handles.
        // SAFETY: `processor_handles.as_mut_ptr()` points to a memory block of sufficient size.
        //  According the AMD-SMI library documentation, the function writes at most `processor_count` handles ensuring no out-of-bounds access occurs.
        let result = unsafe {
            self.amdsmi
                .shared
                .inner
                .lib_stable
                .amdsmi_get_processor_handles(
                    self.inner,
                    &mut processor_count,
                    processor_handles.as_mut_ptr(),
                )
        };

        self.amdsmi.check_status(result)?;

        processor_handles.truncate(processor_count as usize);

        Ok(processor_handles
            .into_iter()
            .map(|s|
                // SAFETY : pointer `s` should never be null as it is obtained from `amdsmi_get_processor_handles`
                // and the call to `check_status` ensures all pointers returned are valid 
                unsafe { self.create_handle(s) })
            .collect())
    }
}

/// Handle to a processor in a [socket](SocketHandle).
#[cfg_attr(feature = "mock", automock)]
pub trait ProcessorHandle {
    /// Retrieves a [`AmdEngineUsage`] structure containing all data about GPU device activities.
    fn device_activity(&self) -> Result<AmdEngineUsage, AmdError>;

    /// Retrieves globals [`AmdAsicInfo`] information about a GPU device.
    fn device_asic_info(&self) -> Result<AmdAsicInfo, AmdError>;

    /// Retrieves metrics about the GPU clock.
    ///
    /// # Arguments
    ///
    /// - `clk_type`: Clock devices existing among [`AmdClkType`] on hardware.
    fn device_clock_info(&self, clk_type: AmdClkType) -> Result<AmdClockInfo, AmdError>;

    /// Retrieves a [`AmdEnergyConsumption`] structure containing data about energy consumption of the GPU device.
    fn device_energy_consumption(&self) -> Result<AmdEnergyConsumption, AmdError>;

    /// Retrieves the fan speed ratio.
    fn device_fan_speed(&self, sensor_index: u32) -> Result<f32, AmdError>;

    /// Retrieves the memory consumption of the GPU device.
    ///
    /// # Arguments
    ///
    /// - `mem_type`: Memory devices existing among [`AmdMemoryType`] on hardware.
    fn device_memory_usage(&self, mem_type: AmdMemoryType) -> Result<u64, AmdError>;

    /// Retrieves the PCI bus traffic used by the GPU device.
    fn device_pci_usage(&self) -> Result<AmdPciTraffic, AmdError>;

    /// Retrieves a [`AmdPowerInfo`] structure containing all data about GPU device power consumption.
    fn device_power_info(&self) -> Result<AmdPowerInfo, AmdError>;
    /// Retrieves the power management status accessability of the GPU device.
    fn is_power_managment_enabled(&self) -> Result<bool, AmdError>;

    /// Retrieves data about the processes that are currently running on the GPU device.
    fn device_process_list(&self) -> Result<Vec<AmdProcessInfo>, AmdError>;

    /// Retrieves the temperature of a given area of the GPU device.
    ///
    /// # Arguments
    ///
    /// - `sensor_type`: Thermal sensor [`AmdTemperatureType`] on AMD GPU hardware.
    /// - `metric`: Temperature type [`AmdTemperatureMetric`] analyzed (current, average...).
    fn device_temperature(
        &self,
        sensor_type: AmdTemperatureType,
        metric: AmdTemperatureMetric,
    ) -> Result<i64, AmdError>;

    /// Retrieves the UUID of the GPU device.
    fn device_uuid(&self) -> Result<String, AmdError>;

    /// Retrieves the voltage of a given area of the GPU device, in milliVolt.
    ///
    /// # Arguments
    ///
    /// - `sensor_type`: Voltage retrieved by a [`AmdVoltageType`] sensor on AMD GPU hardware.
    /// - `metric`: Voltage type [`AmdVoltageMetric`] analyzed (current, average...).
    fn device_voltage(
        &self,
        sensor_type: AmdVoltageType,
        metric: AmdVoltageMetric,
    ) -> Result<i64, AmdError>;

    /// Returns the current `occupancy` of the process `pid` on the GPU with id `kfd_id`.
    fn get_occupancy(
        &self,
        pid: u32,
        kfd_id: u64,
        io_buf: &mut Vec<u8>,
    ) -> Result<u64, std::io::Error>;

    /// Returns the current `vram` of the process `pid` on the GPU with id `kfd_id`.
    fn get_vram(&self, pid: u32, kfd_id: u64, io_buf: &mut Vec<u8>) -> Result<u64, std::io::Error>;

    /// Returns the current `evicted_time` of the process `pid` on the GPU with id `kfd_id`.
    fn get_evicted_ms(
        &self,
        pid: u32,
        kfd_id: u64,
        io_buf: &mut Vec<u8>,
    ) -> Result<u64, std::io::Error>;

    /// Returns the current `sdma` of the process `pid` on the GPU with id `kfd_id`.
    fn get_sdma(&self, pid: u32, kfd_id: u64, io_buf: &mut Vec<u8>) -> Result<u64, std::io::Error>;
}

impl ProcessorHandle for AmdProcessorHandle {
    fn device_activity(&self) -> Result<AmdEngineUsage, AmdError> {
        // Allocate uninitialized memory for the structure and avoid reading uninitialized memory before the FFI call.
        let mut info = MaybeUninit::<stable::amdsmi_engine_usage_t>::uninit();

        // SAFETY: Pass a raw pointer to uninitialized memory to the FFI function.
        // According to AMD-SMI documentation, the function fully initializes the structure on success.
        // The `SUCCESS` return code `amdsmi_status_t` is checked before using the data.
        let result = unsafe {
            self.amdsmi
                .shared
                .inner
                .lib_stable
                .amdsmi_get_gpu_activity(self.inner, info.as_mut_ptr())
        };

        self.amdsmi.check_status(result)?;

        // SAFETY: `assume_init()` is safe because the FFI call succeeded and fully initialized `info`.
        let info = unsafe { info.assume_init() };
        Ok(info.into())
    }

    fn device_asic_info(&self) -> Result<AmdAsicInfo, AmdError> {
        AmdAsicInfo::get(self)
    }

    fn device_clock_info(&self, clk_type: AmdClkType) -> Result<AmdClockInfo, AmdError> {
        AmdClockInfo::get(self, clk_type)
    }

    fn device_energy_consumption(&self) -> Result<AmdEnergyConsumption, AmdError> {
        let mut consumption = AmdEnergyConsumption::default();

        // SAFETY: Pass mutable pointers to the fields of `consumption` to the FFI function.
        // According to AMD-SMI documentation, the function writes all values on success and will not write beyond the memory locations provided.
        // The `SUCCESS` return code `amdsmi_status_t` is checked before using the data.
        let result = unsafe {
            self.amdsmi.shared.inner.lib_stable.amdsmi_get_energy_count(
                self.inner,
                &mut consumption.energy,
                &mut consumption.resolution,
                &mut consumption.timestamp,
            )
        };

        self.amdsmi.check_status(result)?;
        Ok(consumption)
    }

    fn device_fan_speed(&self, sensor_index: u32) -> Result<f32, AmdError> {
        let mut speed = 0;

        // SAFETY: Pass a mutable pointer to `speed` for the FFI function to write the current fan speed.
        // According to AMD-SMI documentation, the function writes a value between 0 and `AMDSMI_MAX_FAN_SPEED` to this pointer.
        // The `SUCCESS` return code `amdsmi_status_t` is checked before using the data.
        let result = unsafe {
            self.amdsmi
                .shared
                .inner
                .lib_stable
                .amdsmi_get_gpu_fan_speed(self.inner, sensor_index, &mut speed)
        };

        self.amdsmi.check_status(result)?;
        Ok((speed as f32 * 100.0) / stable::AMDSMI_MAX_FAN_SPEED as f32)
    }

    fn device_memory_usage(&self, mem_type: AmdMemoryType) -> Result<u64, AmdError> {
        let mut used = 0;

        // SAFETY: Pass a mutable pointer to `used` for the FFI function to write the memory usage.
        // According to AMD-SMI documentation, the function will write a valid value on success and will not write outside the provided memory location.
        // The `SUCCESS` return code `amdsmi_status_t` is checked before using the data.
        let result = unsafe {
            self.amdsmi
                .shared
                .inner
                .lib_stable
                .amdsmi_get_gpu_memory_usage(self.inner, mem_type, &mut used)
        };

        self.amdsmi.check_status(result)?;
        Ok(used)
    }

    fn device_pci_usage(&self) -> Result<AmdPciTraffic, AmdError> {
        let mut usage = AmdPciTraffic {
            sent: 0,
            received: 0,
            max_pkt_sz: 0,
        };

        // SAFETY: Pass mutable pointers to the fields of `usage` to the FFI function.
        // According to AMD-SMI documentation, the function writes all values on success or ignored them.
        // The `SUCCESS` return code `amdsmi_status_t` is checked before using the data.
        let result = unsafe {
            self.amdsmi
                .shared
                .inner
                .lib_stable
                .amdsmi_get_gpu_pci_throughput(
                    self.inner,
                    &mut usage.sent,
                    &mut usage.received,
                    &mut usage.max_pkt_sz,
                )
        };

        self.amdsmi.check_status(result)?;
        Ok(usage)
    }

    fn device_power_info(&self) -> Result<AmdPowerInfo, AmdError> {
        AmdPowerInfo::get(self)
    }

    fn is_power_managment_enabled(&self) -> Result<bool, AmdError> {
        let mut enabled = false;

        // SAFETY: Pass a mutable pointer to `enabled` for the FFI function to write the power management status.
        // According to AMD-SMI documentation, the function will write a valid boolean value on success.
        // The `SUCCESS` return code `amdsmi_status_t` is checked before using the data.
        let result = unsafe {
            self.amdsmi
                .shared
                .inner
                .lib_stable
                .amdsmi_is_gpu_power_management_enabled(self.inner, &mut enabled)
        };

        self.amdsmi.check_status(result)?;
        Ok(enabled)
    }

    fn device_temperature(
        &self,
        sensor_type: AmdTemperatureType,
        metric: AmdTemperatureMetric,
    ) -> Result<i64, AmdError> {
        let mut temperature = 0;

        // SAFETY: Pass a mutable pointer to `temperature` for the FFI function to write the temperature value.
        // According to AMD-SMI documentation, the function writes the value to this pointer.
        // The `SUCCESS` return code `amdsmi_status_t` is checked before using the data.
        let result = unsafe {
            self.amdsmi.shared.inner.lib_stable.amdsmi_get_temp_metric(
                self.inner,
                sensor_type,
                metric,
                &mut temperature,
            )
        };

        self.amdsmi.check_status(result)?;
        Ok(temperature)
    }

    fn device_voltage(
        &self,
        sensor_type: AmdVoltageType,
        metric: AmdVoltageMetric,
    ) -> Result<i64, AmdError> {
        let mut voltage = 0;

        // SAFETY: Pass a non-null mutable pointer to `voltage` for the FFI function to write the voltage value.
        // According to AMD-SMI documentation, the function writes the value to this pointer.
        // The value is only read after confirming that the return status is SUCCESS.
        // The `SUCCESS` return code `amdsmi_status_t` is checked before using the data.
        let result = unsafe {
            self.amdsmi
                .shared
                .inner
                .lib_stable
                .amdsmi_get_gpu_volt_metric(self.inner, sensor_type, metric, &mut voltage)
        };

        self.amdsmi.check_status(result)?;
        Ok(voltage)
    }

    fn device_process_list(&self) -> Result<Vec<AmdProcessInfo>, AmdError> {
        AmdProcessInfo::list(self)
    }

    fn device_uuid(&self) -> Result<String, AmdError> {
        let mut uuid_buffer = [0 as c_char; stable::AMDSMI_GPU_UUID_SIZE as usize];
        let mut uuid_length = stable::AMDSMI_GPU_UUID_SIZE;

        // SAFETY: According to AMD-SMI documentation, the function will not write beyond `uuid_length`.
        // `uuid_length` must be initialized to the buffer size, and the function will update it with the actual length.
        let result = unsafe {
            self.amdsmi
                .shared
                .inner
                .lib_stable
                .amdsmi_get_gpu_device_uuid(self.inner, &mut uuid_length, uuid_buffer.as_mut_ptr())
        };

        self.amdsmi.check_status(result)?;

        let uuid = c_buffer_to_string(uuid_buffer.as_slice());
        Ok(uuid)
    }

    fn get_occupancy(
        &self,
        pid: u32,
        kfd_id: u64,
        io_buf: &mut Vec<u8>,
    ) -> Result<u64, std::io::Error> {
        self.kfd_cache.get_occupancy(pid, kfd_id, io_buf)
    }

    fn get_vram(&self, pid: u32, kfd_id: u64, io_buf: &mut Vec<u8>) -> Result<u64, std::io::Error> {
        self.kfd_cache.get_vram(pid, kfd_id, io_buf)
    }

    fn get_evicted_ms(
        &self,
        pid: u32,
        kfd_id: u64,
        io_buf: &mut Vec<u8>,
    ) -> Result<u64, std::io::Error> {
        self.kfd_cache.get_evicted_ms(pid, kfd_id, io_buf)
    }

    fn get_sdma(&self, pid: u32, kfd_id: u64, io_buf: &mut Vec<u8>) -> Result<u64, std::io::Error> {
        self.kfd_cache.get_sdma(pid, kfd_id, io_buf)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::NamedTempFile;

    use super::*;
    use std::io::Write;

    /// Checks that the path built in the sysfs is correct for each metric.
    #[test]
    fn test_kfd_file_paths() {
        let pid = 1;
        let kfd_id = 12345;

        let sysfs_path = KfdCache::build_sysfs_path();

        assert_eq!(
            KfdFile::build_occupancy_path(&sysfs_path, pid, kfd_id),
            format!("/sys/class/kfd/kfd/proc/{pid}/stats_{kfd_id}/cu_occupancy")
        );

        assert_eq!(
            KfdFile::build_vram_path(&sysfs_path, pid, kfd_id),
            format!("/sys/class/kfd/kfd/proc/{pid}/vram_{kfd_id}")
        );

        assert_eq!(
            KfdFile::build_evicted_ms_path(&sysfs_path, pid, kfd_id),
            format!("/sys/class/kfd/kfd/proc/{pid}/stats_{kfd_id}/evicted_ms")
        );

        assert_eq!(
            KfdFile::build_sdma_path(&sysfs_path, pid, kfd_id),
            format!("/sys/class/kfd/kfd/proc/{pid}/sdma_{kfd_id}")
        );
    }

    /// Checks that files are only opened once then read for each process and GPU.
    #[test]
    fn test_read_or_create_kfd_caching_behavior() {
        let mock_kfd_id = Some(12345);
        let kfd_cache = KfdCache::new(mock_kfd_id);

        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write(b"42").unwrap();
        let test_path = temp_file.path().to_str().unwrap();
        let mut io_buf = vec![0u8; 128];

        let first_result = kfd_cache.read_or_create(test_path.to_string(), &mut io_buf);
        assert!(first_result.is_ok(), "First call should succeed");
        assert_eq!(first_result.unwrap(), 42);

        assert_eq!(
            kfd_cache.kfd_files.borrow().len(),
            1,
            "Map should contain 1 file"
        );
        assert!(kfd_cache.kfd_files.borrow().contains_key(test_path));

        let second_result = kfd_cache.read_or_create(test_path.to_string(), &mut io_buf);
        assert!(second_result.is_ok(), "Second call should succeed");
        assert_eq!(second_result.unwrap(), 42);

        assert_eq!(
            kfd_cache.kfd_files.borrow().len(),
            1,
            "Map size should still be 1"
        );

        let mut other_file = NamedTempFile::new().unwrap();
        other_file.write(b"43").unwrap();
        let other_path = other_file.path().to_str().unwrap();
        let third_result = kfd_cache.read_or_create(other_path.to_string(), &mut io_buf);
        assert!(third_result.is_ok());
        assert_eq!(third_result.unwrap(), 43);

        assert_eq!(
            kfd_cache.kfd_files.borrow().len(),
            2,
            "Map should contain 2 files"
        );
        assert!(
            kfd_cache.kfd_files.borrow().contains_key(test_path)
                && kfd_cache.kfd_files.borrow().contains_key(other_path)
        );
    }

    /// Checks that measures are correctly read from files.
    #[test]
    fn test_kfd_file_measure() -> std::io::Result<()> {
        let mut temp_file = NamedTempFile::new()?;
        writeln!(temp_file, "42")?;

        let mut kfd_file = KfdFile::new(temp_file.path().to_str().unwrap().to_string())?;

        let mut io_buf = Vec::new();

        let result = kfd_file.measure(&mut io_buf)?;

        assert_eq!(result, 42);

        Ok(())
    }
}
