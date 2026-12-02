// Build with arm-none-eabi-g++ 13.3.1 from this directory:
//   arm-none-eabi-g++ -mcpu=cortex-m4 -mthumb -mfloat-abi=soft -g -O0 -std=c++14 \
//     -fno-exceptions -fno-rtti -fno-threadsafe-statics -nostdlib -nostartfiles -ffreestanding \
//     -ffile-prefix-map="$(pwd)=." -fdebug-prefix-map="$(pwd)=." \
//     -T linker.ld -Wl,--gc-sections main.cpp -o ../../stm32f303_gcc-13.3.1/firmware.elf

using uint32_t = unsigned int;
static_assert(sizeof(uint32_t) == 4, "");

extern uint32_t _estack;
extern uint32_t _sidata;
extern uint32_t _sdata;
extern uint32_t _edata;
extern uint32_t _sbss;
extern uint32_t _ebss;

extern "C" int main();

extern "C" void Default_Handler() {
    while (true) {
    }
}

extern "C" void Reset_Handler() {
    uint32_t *src = &_sidata;
    uint32_t *dst = &_sdata;
    while (dst < &_edata) {
        *dst++ = *src++;
    }
    dst = &_sbss;
    while (dst < &_ebss) {
        *dst++ = 0;
    }
    (void)main();
    while (true) {
    }
}

using VectorEntry = void (*)();

__attribute__((section(".isr_vector"), used)) const VectorEntry vectors[16] = {
    reinterpret_cast<VectorEntry>(&_estack),
    Reset_Handler,
    Default_Handler,
    Default_Handler,
    Default_Handler,
    Default_Handler,
    Default_Handler,
    nullptr,
    nullptr,
    nullptr,
    nullptr,
    Default_Handler,
    Default_Handler,
    nullptr,
    Default_Handler,
    Default_Handler,
};

struct Reading {
    uint32_t sample;
    bool valid;
};

class Sensor {
public:
    bool ready;
    bool calibrating;
    uint32_t count;
    Reading last;

    __attribute__((noinline)) void record(bool active, uint32_t value) {
        int samples[3] = {10, 20, 30};
        uint32_t total = value;
        for (int s : samples) {
            total += static_cast<uint32_t>(s);
            if (s == 30) {
                this->count = total;
                this->last.sample = total;
                this->last.valid = active;
                __asm volatile("bkpt #0");
            }
        }
    }

    __attribute__((noinline)) void poll(bool flag) {
        this->ready = true;
        this->calibrating = false;
        this->record(flag, 42);
    }
};

Sensor g_sensor = {false, true, 0, {0, false}};
Sensor *const g_sensor_ptr = &g_sensor;

extern "C" int main() {
    bool trigger = true;
    g_sensor_ptr->poll(trigger);
    while (true) {
    }
}
