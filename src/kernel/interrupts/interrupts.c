#include "interrupts.h"

#include "process.h"

#include <interrupts.h>
#include <memory.h>
#include <stddef.h>
#include <syscall.h>
#include <util.h>

#define IDT_ENTRY(i)                                                           \
    idtEntries[i].offsetLow = U32(&idtHandler##i) & 0xFFFF;                    \
    idtEntries[i].offsetHigh = U32(&idtHandler##i) >> 16;

extern void *idt;
extern GDTEntry newGDT;
extern TSS tss;

ListElement *interruptSubscriptions[255];

__attribute__((section(".sharedFunctions")))
__attribute__((aligned(0x10))) IdtEntry idtEntries[256] = {};

ListElement *exceptionSubscriptions;
extern File interrupt_files[256];
extern ProcessThread *current_thread;
extern uint32_t interruptReturn;

void onInterrupt(void *cr2, void *cr3, uint32_t edi, uint32_t esi, uint32_t ebp, uint32_t _esp, uint32_t ebx, uint32_t edx, uint32_t ecx, uint32_t eax, uint32_t intNo, uint32_t errorCode,
                 uint32_t eip, uint32_t cs, uint32_t eflags, uint32_t esp) {
    uint32_t data = '1';
    File *file = &interrupt_files[intNo];
    if (!file->data) {
        return;
    }
    uint32_t bytes_written;
    fifo_write(file, &data, 1, &bytes_written, NULL);
    return;
    // TODO: make sure there actually is enough space on the stack here....
    uint32_t newStack[] = {
        U32(&interruptReturn), edi, esi, ebp, U32(current_thread->esp) + 4, ebx, edx, ecx, eax, eip,
    };
    current_thread->esp = PTR(esp) - sizeof(newStack);
    current_thread->function = 0;
    listAdd(&threads_to_process, current_thread);
    memcpy(newStack,
           mapTemporaryA(getPhysicalAddress(
               current_thread->process->memory_information.pageDirectory,
               current_thread->esp)),
           sizeof(newStack));
}

static void com1_write_char(char c) {
    uint8_t status;
    do {
        asm volatile("inb %1, %0" : "=a"(status) : "Nd"((uint16_t)0x3FD));
    } while ((status & 0x20) == 0);
    asm volatile("outb %0, %1" : : "a"((uint8_t)c), "Nd"((uint16_t)0x3F8));
}

static void com1_write_str(const char *s) {
    while (*s) {
        if (*s == '\n') {
            com1_write_char('\r');
        }
        com1_write_char(*s++);
    }
}

static void com1_write_hex(uint32_t val) {
    char buf[9];
    buf[8] = '\0';
    for (int i = 7; i >= 0; i--) {
        uint8_t nibble = val & 0xF;
        buf[i] = nibble < 10 ? ('0' + nibble) : ('a' + nibble - 10);
        val >>= 4;
    }
    com1_write_str(buf);
}

void onException(void *cr2, void *cr3, uint32_t edi, uint32_t esi, uint32_t ebp, uint32_t _esp, uint32_t ebx, uint32_t edx, uint32_t ecx, uint32_t eax, uint32_t intNo, uint32_t errorCode,
                 uint32_t eip, uint32_t cs, uint32_t eflags, uint32_t esp) {
    if (intNo == 0x0E && (errorCode & 1) == 0) {
        // Page not present: check if it's within a stack VMA
        VirtualMemoryEntry *stack_vma = NULL;
        foreach (current_thread->process->virtual_memory_entries, VirtualMemoryEntry *, current_virtual, {
            if (current_virtual->virtual <= cr2 && current_virtual->virtual + current_virtual->size > cr2) {
                stack_vma = current_virtual;
                break;
            }
        });
        if (stack_vma && stack_vma->type == MEM_TYPE_STACK) {
            uint32_t fault_page = (uint32_t)cr2 & ~0xFFF;
            PhysicalMemoryEntry *physical = get_single_page_physical_memory_entry();
            physical->refcount = 1;
            void *mapped = mapTemporaryA(physical->physical);
            memset(mapped, 0, 4096);
            MemoryMapping *mapping = malloc(sizeof(MemoryMapping));
            mapping->physical = physical;
            mapping->virtual = PTR(fault_page);
            mapping->copy_on_write = false;
            listAdd(&stack_vma->mappings, mapping);
            PageTableEntry *entry = map(&current_thread->process->memory_information,
                                        physical->physical, mapping->virtual, true);
            entry->writable = 1;
            entry->available = 1;
            goto resume;
        }
    }

    if (intNo == 0x0E && errorCode == 7) {
        // page-protection violation, write access and in usermode
        // we are probaly dealing with a copy-on-write page here.
        PhysicalMemoryEntry *physical = NULL;
        MemoryMapping *mapping = NULL;
        VirtualMemoryEntry *virtual = NULL;
        foreach (
            current_thread->process->virtual_memory_entries,
            VirtualMemoryEntry *, current_virtual, {
                if (current_virtual->virtual > cr2 ||
                    current_virtual->virtual + current_virtual->size <= cr2) {
                    continue;
                }
                foreach (
                    current_virtual->mappings, MemoryMapping *, current_mapping,
                    {
                        if (current_mapping->virtual > cr2 ||
                            current_mapping->virtual +
                                    4096 *
                                        current_mapping->physical->page_count <=
                                cr2) {
                            continue;
                        }
                        physical = current_mapping->physical;
                        mapping = current_mapping;
                        virtual = current_virtual;
                        break;
                    })
                    ;
            })
            ;
        if (!physical || !mapping || !virtual) {
            com1_write_str("\r\n[KERNEL PANIC] COW fault at CR2=0x");
            com1_write_hex((uint32_t)cr2);
            com1_write_str(" not found in VMAs! Terminating thread.\r\n");
            terminate_thread(current_thread);
            return;
        }
        if (physical->refcount == 1) {
            for (uint32_t i = 0; i < physical->page_count; i++) {
                PageTableEntry *entry =
                    map(&current_thread->process->memory_information,
                        physical->physical + 4096 * i,
                        mapping->virtual + 4096 * i, true);
                entry->writable = 1;
                entry->available = 1;
            }
            mapping->copy_on_write = false;
        } else {
            physical->refcount--;
            PhysicalMemoryEntry *new_physical =
                malloc(sizeof(PhysicalMemoryEntry));
            new_physical->physical = getPhysicalPages(physical->page_count);
            new_physical->page_count = physical->page_count;
            mapping->physical = new_physical;
            new_physical->refcount = 1;
            mapping->copy_on_write = false;
            for (uint32_t i = 0; i < physical->page_count; i++) {
                memcpy(mapTemporaryA(physical->physical + 4096 * i),
                       mapTemporaryB(new_physical->physical + 4096 * i), 4096);
                PageTableEntry *entry =
                    map(&current_thread->process->memory_information,
                        new_physical->physical + 4096 * i,
                        mapping->virtual + 4096 * i, true);
                entry->writable = 1;
                entry->available = 1;
            }
        }
        goto resume;
    }

    com1_write_str("\r\n[KERNEL PANIC] Unhandled Exception 0x");
    com1_write_hex(intNo);
    com1_write_str(" (errorCode=0x");
    com1_write_hex(errorCode);
    com1_write_str(") at EIP=0x");
    com1_write_hex(eip);
    com1_write_str(" CR2=0x");
    com1_write_hex((uint32_t)cr2);
    com1_write_str(" CR3=0x");
    com1_write_hex((uint32_t)cr3);
    com1_write_str(" CS=0x");
    com1_write_hex(cs);
    com1_write_str(" ESP=0x");
    com1_write_hex(esp);
    com1_write_str(" in Process PID=");
    if (current_thread && current_thread->process) {
        com1_write_hex(current_thread->process->id);
        com1_write_str(" '");
        if (current_thread->process->process_files[PROC_FILE_EXECUTABLE].data) {
            com1_write_str((char *)current_thread->process->process_files[PROC_FILE_EXECUTABLE].data);
        }
        com1_write_str("'\r\n");
        com1_write_str("Stack dump:\r\n");
        for (int i = 0; i < 16; i++) {
            uint32_t uaddr = esp + i * 4;
            void *phys = getPhysicalAddress(current_thread->process->memory_information.pageDirectory, PTR(uaddr));
            if (phys) {
                uint32_t val = *(uint32_t *)mapTemporaryB(phys);
                com1_write_str("  [ESP+");
                com1_write_hex(i * 4);
                com1_write_str("] = 0x");
                com1_write_hex(val);
                com1_write_str("\r\n");
            }
        }
        process_exit(current_thread->process, 128 + intNo);
    } else {
        com1_write_str("NONE\r\n");
        if (current_thread) {
            terminate_thread(current_thread);
        }
    }
    while (1);
    return;

resume:
    // TODO: make sure there actually is enough space on the stack here....
    uint32_t newStack[] = {
        U32(&interruptReturn), edi, esi, ebp, 0, ebx, edx, ecx, eax, eip,
    };
    current_thread->esp = PTR(esp) - sizeof(newStack);
    current_thread->function = 0;
    listAdd(&threads_to_process, current_thread);
    memcpy(newStack,
           mapTemporaryA(getPhysicalAddress(
               current_thread->process->memory_information.pageDirectory,
               current_thread->esp)),
           sizeof(newStack));
}

extern void *interruptStack;

void setupPic();

void registerInterrupts() {
    setupPic();
    GDTEntry *currentGdt = &newGDT;
    currentGdt[5].limit = sizeof(TSS);
    currentGdt[5].baseLow = U32(&tss);
    currentGdt[5].baseMid = U32(&tss) >> 16;
    currentGdt[5].baseHigh = U32(&tss) >> 24;
    currentGdt[5].access = 0xE9;
    currentGdt[5].granularity = 0;
    currentGdt[3].access = 0xFE;
    currentGdt[4].access = 0xF2;
    tss.ss0 = tss.ss = 0x10;
    tss.esp0 = tss.esp = U32(&interruptStack) + 1024;
    asm("mov $40, %%ax" ::);
    asm("ltr %%ax" ::);
    for (uint16_t i = 0; i < 256; i++) {
        idtEntries[i].reserved = 0;
        idtEntries[i].type = 0xEE;
        idtEntries[i].segment = 0x8;
    }
    TIMES(IDT_ENTRY);
    InterruptTablePointer pointer = {
        .base = U32(&idtEntries),
        .limit = sizeof(idtEntries) - 1,
    };
    asm("lidt %0" ::"m"(pointer));
    asm("sti");
}

#define outb(port, value)                                                      \
    asm("outb %0, %1" : : "a"((uint8_t)value), "Nd"(port));

void setupPic() {
    // sadly I have to do this here, because the PIC will trigger before the
    // PIC driver has a chance to set it up
    outb(0x20, 0x11);
    outb(0xA0, 0x11);
    outb(0x21, 32);
    outb(0xA1, 40);
    outb(0x21, 0x04);
    outb(0xA1, 0x02);
    outb(0x21, 0x1);
    outb(0xA1, 0x1);
    outb(0x21, 0xFF);
    outb(0xA1, 0xFF);
}
