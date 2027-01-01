/* Keeps a MiniDSP from freezing after a computer used it above 48 kHz: docs/bug-usb-clock-freeze.md */

#include <string.h>

#include "esp_log.h"
#include "esp_rom_sys.h"
#include "freertos/FreeRTOS.h"
#include "freertos/semphr.h"
#include "freertos/task.h"
#include "hal/usb_dwc_hal.h"
#include "hcd.h"
#include "usb_private.h"

#ifdef USB_DWC_HAL_INIT_HAS_CONFIG
#error "the host library now calls usb_dwc_hal_init_with_config(): wrap that function instead"
#endif

#define RESET_MS 30
#define RECOVERY_US 1000
#define ANSWER_TIMEOUT_MS 1000
#define MAX_UNANSWERED 2
#define RETRY_MS 2000

static const char *const TAG = "usb-clock-guard";

/* SET_CUR, sampling frequency of clock source 0x29, 48000. To interface 1: in
   the MiniDSP's firmware update mode, interface 0 would take it as an update. */
static const uint8_t SET_48_KHZ[] = {0x21, 0x01, 0x00, 0x01, 0x01, 0x29, 0x04, 0x00, 0x80, 0xBB, 0x00, 0x00};

static usb_dwc_hal_context_t *s_usb;
static int s_unanswered;
static TickType_t s_powered_at;

void __real_usb_dwc_hal_init(usb_dwc_hal_context_t *usb, int port);
esp_err_t __real_hcd_port_command(hcd_port_handle_t port, hcd_port_cmd_t command);

static bool on_pipe_event(hcd_pipe_handle_t pipe, hcd_pipe_event_t event, void *done, bool in_isr)
{
    BaseType_t woken = pdFALSE;
    if (in_isr) {
        xSemaphoreGiveFromISR(done, &woken);
    } else {
        xSemaphoreGive(done);
    }
    return woken == pdTRUE;
}

static void reset_port(void)
{
    const usb_dwc_hal_fifo_config_t fifo = {.rx_fifo_lines = 64, .nptx_fifo_lines = 32, .ptx_fifo_lines = 32};
    usb_dwc_hal_set_fifo_config(s_usb, &fifo);
    usb_dwc_hal_port_toggle_reset(s_usb, true);
    vTaskDelay(pdMS_TO_TICKS(RESET_MS) + 1);
    usb_dwc_hal_port_toggle_reset(s_usb, false);
    esp_rom_delay_us(RECOVERY_US);
}

/* Returns the transfer status, or -1 if nothing was sent. */
static int send(hcd_port_handle_t port, urb_t *urb, SemaphoreHandle_t done, UBaseType_t priority)
{
    usb_speed_t speed;
    hcd_pipe_handle_t pipe = NULL;
    bool sent = false;
    if (hcd_port_get_speed(port, &speed) == ESP_OK && speed == USB_SPEED_FULL) {
        const hcd_pipe_config_t config = {
            .callback = on_pipe_event,
            .callback_arg = done,
            .dev_speed = speed,
        };
        sent = hcd_pipe_alloc(port, &config, &pipe) == ESP_OK && hcd_urb_enqueue(pipe, urb) == ESP_OK;
    }
    vTaskPrioritySet(NULL, priority);
    if (sent) {
        xSemaphoreTake(done, pdMS_TO_TICKS(ANSWER_TIMEOUT_MS));
        if (hcd_pipe_get_event(pipe) != HCD_PIPE_EVENT_URB_DONE) {
            hcd_pipe_command(pipe, HCD_PIPE_CMD_HALT);
            hcd_pipe_command(pipe, HCD_PIPE_CMD_FLUSH);
        }
        hcd_urb_dequeue(pipe);
    }
    if (pipe != NULL) {
        ESP_ERROR_CHECK(hcd_pipe_free(pipe));
    }
    return sent ? (int)urb->transfer.status : -1;
}

static void set_48_khz(hcd_port_handle_t port)
{
    SemaphoreHandle_t done = xSemaphoreCreateBinary();
    urb_t *urb = urb_alloc(sizeof(SET_48_KHZ), 0);
    if (done != NULL && urb != NULL) {
        memcpy(urb->transfer.data_buffer, SET_48_KHZ, sizeof(SET_48_KHZ));
        urb->transfer.num_bytes = sizeof(SET_48_KHZ);
        const UBaseType_t priority = uxTaskPriorityGet(NULL);
        vTaskPrioritySet(NULL, configMAX_PRIORITIES - 1);
        reset_port();
        const int status = send(port, urb, done, priority);
        if (status == USB_TRANSFER_STATUS_COMPLETED || status == USB_TRANSFER_STATUS_STALL) {
            s_unanswered = 0;
        } else if (status >= 0) {
            s_unanswered++;
        }
        if (status == USB_TRANSFER_STATUS_COMPLETED) {
            ESP_LOGI(TAG, "USB clock of the new device set to 48 kHz");
        } else if (status < 0) {
            ESP_LOGI(TAG, "new device not asked for 48 kHz: gone, or not Full Speed");
        } else {
            ESP_LOGI(TAG, "the new device did not take 48 kHz (transfer status %d)", status);
        }
    } else {
        ESP_LOGE(TAG, "no memory: the new device is not protected");
    }
    if (urb != NULL) {
        urb_free(urb);
    }
    if (done != NULL) {
        vSemaphoreDelete(done);
    }
}

void __wrap_usb_dwc_hal_init(usb_dwc_hal_context_t *usb, int port)
{
    __real_usb_dwc_hal_init(usb, port);
    s_usb = usb;
}

esp_err_t __wrap_hcd_port_command(hcd_port_handle_t port, hcd_port_cmd_t command)
{
    if (command == HCD_PORT_CMD_POWER_ON) {
        s_powered_at = xTaskGetTickCount();
    } else if (command == HCD_PORT_CMD_RESET && hcd_port_get_state(port) == HCD_PORT_STATE_DISABLED) {
        if (xTaskGetTickCount() - s_powered_at > pdMS_TO_TICKS(RETRY_MS)) {
            s_unanswered = 0;
        }
        if (s_usb == NULL) {
            ESP_LOGE(TAG, "the host library was set up another way: the new device is not protected");
        } else if (s_unanswered < MAX_UNANSWERED) {
            set_48_khz(port);
        } else {
            ESP_LOGW(TAG, "new device not asked for 48 kHz: the last %d requests got no answer", MAX_UNANSWERED);
        }
    }
    return __real_hcd_port_command(port, command);
}
