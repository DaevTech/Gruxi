use crate::core::maintenance_manager::get_maintenance_manager;
use crate::core::monitoring::get_monitoring_state;
use crate::core::os_signal::start_os_signal_handling;

pub async fn start_background_tasks() {
    // Start the OS signal handling
    start_os_signal_handling();

    // Init monitoring and start background task
    get_monitoring_state().initialize_monitoring();

    // Start the maintenance manager background task
    get_maintenance_manager().initiate_maintenance().await;
}
