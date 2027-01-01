idf_component_register(SRCS "usb_clock_guard.c" PRIV_REQUIRES espressif__usb esp_hal_usb)

idf_component_get_property(usb_dir espressif__usb COMPONENT_DIR)
target_include_directories(${COMPONENT_LIB} PRIVATE "${usb_dir}/private_include")
foreach(function hcd_port_command usb_dwc_hal_init)
    target_link_libraries(${COMPONENT_LIB} INTERFACE "-Wl,--wrap=${function}" "-u __wrap_${function}")
endforeach()
